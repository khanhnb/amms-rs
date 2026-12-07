use super::{
    amm::{AutomatedMarketMaker, AMM},
    error::{AMMError, BatchContractError},
    factory::{AutomatedMarketMakerFactory, DiscoverySync},
    get_token_decimals, Token,
};
use crate::{
    amms::{
        amm::{AMMType, FlashType, SwapType},
        consts::{MAX_CODE_SIZE, U256_1},
        uniswap_v3::GetUniswapV3PoolTickBitmapBatchRequest::TickBitmapInfo,
    },
    finish_progress, update_progress,
};
use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{aliases::I56, Address, Bytes, Signed, B256, I256, U160, U256},
    providers::Provider,
    rpc::types::{Filter, FilterSet, Log},
    sol,
    sol_types::{SolCall, SolEvent, SolValue},
    transports::BoxFuture,
};
use futures::{stream::FuturesUnordered, StreamExt};
use indicatif::ProgressBar;
use rayon::iter::{IntoParallelRefIterator, ParallelDrainRange, ParallelIterator};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    future::Future,
    hash::Hash,
    str::FromStr,
};
use thiserror::Error;
use tracing::{info, warn};
use uniswap_v3_math::error::UniswapV3MathError;
use uniswap_v3_math::tick_math::{MAX_SQRT_RATIO, MAX_TICK, MIN_SQRT_RATIO, MIN_TICK};
use GetUniswapV3PoolTickDataBatchRequest::TickDataInfo;

sol! {
    // UniswapV3Factory
    #[allow(missing_docs)]
    #[derive(Debug)]
    #[sol(rpc)]
    contract IUniswapV3Factory {
        /// @notice Emitted when a pool is created
        event PoolCreated(
            address indexed token0,
            address indexed token1,
            uint24 indexed fee,
            int24 tickSpacing,
            address pool
        );
    }

    // Velodrome / Aerodrome Slipstream CLFactory: the pool is keyed by tickSpacing, no fee
    #[allow(missing_docs)]
    #[derive(Debug)]
    contract ICLFactory {
        event PoolCreated(
            address indexed token0,
            address indexed token1,
            int24 indexed tickSpacing,
            address pool
        );
    }
    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IUniswapV3PoolEvents {
        /// @notice Emitted when liquidity is minted for a given position
        event Mint(
            address sender,
            address indexed owner,
            int24 indexed tickLower,
            int24 indexed tickUpper,
            uint128 amount,
            uint256 amount0,
            uint256 amount1
        );

        /// @notice Emitted when a position's liquidity is removed
        event Burn(
            address indexed owner,
            int24 indexed tickLower,
            int24 indexed tickUpper,
            uint128 amount,
            uint256 amount0,
            uint256 amount1
        );

        /// @notice Emitted by the pool for any swaps between token0 and token1
        event Swap(
            address indexed sender,
            address indexed recipient,
            int256 amount0,
            int256 amount1,
            uint160 sqrtPriceX96,
            uint128 liquidity,
            int24 tick
        );
    }


    #[derive(Debug, PartialEq, Eq)]
    #[sol(rpc)]
    contract IUniswapV3Pool {
        function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes calldata data) external returns (int256, int256);
        function tickSpacing() external view returns (int24);
        function fee() external view returns (uint24);
        function token0() external view returns (address);
        function token1() external view returns (address);

    }
}

sol! {
    #[sol(rpc)]
    GetUniswapV3PoolSlot0BatchRequest,
    "src/amms/abi/GetUniswapV3PoolSlot0BatchRequest.json",
}

sol! {
    #[sol(rpc)]
    #[derive(Debug)]
    GetUniswapV3PoolTickBitmapBatchRequest,
    "src/amms/abi/GetUniswapV3PoolTickBitmapBatchRequest.json",
}

sol! {
    #[sol(rpc)]
    #[derive(Debug)]
    GetUniswapV3PoolTickDataBatchRequest,
    "src/amms/abi/GetUniswapV3PoolTickDataBatchRequest.json"
}

// Same input / output as GetUniswapV3PoolTickDataBatchRequest, but decodes the 10 word
// Slipstream `ticks(int24)` layout (only used for `AMMType::VeloSlipstream` pools).
sol! {
    #[sol(rpc)]
    #[derive(Debug)]
    GetSlipstreamPoolTickDataBatchRequest,
    "src/amms/abi/GetSlipstreamPoolTickDataBatchRequest.json"
}

#[derive(Error, Debug)]
pub enum UniswapV3Error {
    #[error(transparent)]
    UniswapV3MathError(#[from] UniswapV3MathError),
    #[error("Liquidity Underflow")]
    LiquidityUnderflow,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UniswapV3Pool {
    pub address: Address,
    pub token_a: Token,
    pub token_b: Token,
    #[serde(skip_serializing, default)] // only serialize static info
    pub liquidity: u128,
    #[serde(skip_serializing, default)]
    pub sqrt_price: U256,
    pub fee: u32,
    #[serde(skip_serializing, default)]
    pub tick: i32,
    pub tick_spacing: i32, // TODO: we can make this a u8, tick spacing will never exceed 200
    #[serde(skip_serializing, default)]
    pub tick_bitmap: HashMap<i16, U256>,
    #[serde(skip_serializing, default)]
    pub ticks: HashMap<i32, Info>,
    pub amm_type: AMMType,
    #[serde(default)]
    pub flash_type: FlashType,
    #[serde(default)]
    pub swap_type: SwapType,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Info {
    pub liquidity_gross: u128,
    pub liquidity_net: i128,
    pub initialized: bool,
    pub fee_growth_outside0_x128: U256,
    pub fee_growth_outside1_x128: U256,
    pub tick_cumulative_outside: I56,
    pub seconds_per_liquidity_outside_x128: U160,
    pub seconds_outside: u32,
}

impl Info {
    pub fn new(
        liquidity_gross: u128,
        liquidity_net: i128,
        initialized: bool,
        fee_growth_outside0_x128: U256,
        fee_growth_outside1_x128: U256,
        tick_cumulative_outside: I56,
        seconds_per_liquidity_outside_x128: U160,
        seconds_outside: u32,
    ) -> Self {
        Info {
            liquidity_gross,
            liquidity_net,
            initialized,
            fee_growth_outside0_x128,
            fee_growth_outside1_x128,
            tick_cumulative_outside,
            seconds_per_liquidity_outside_x128,
            seconds_outside,
        }
    }
}

pub struct CurrentState {
    amount_specified_remaining: I256,
    amount_calculated: I256,
    sqrt_price_x_96: U256,
    tick: i32,
    liquidity: u128,
}

#[derive(Default)]
pub struct StepComputations {
    pub sqrt_price_start_x_96: U256,
    pub tick_next: i32,
    pub initialized: bool,
    pub sqrt_price_next_x96: U256,
    pub amount_in: U256,
    pub amount_out: U256,
    pub fee_amount: U256,
}

pub struct Tick {
    pub liquidity_gross: u128,
    pub liquidity_net: i128,
    pub fee_growth_outside_0_x_128: U256,
    pub fee_growth_outside_1_x_128: U256,
    pub tick_cumulative_outside: U256,
    pub seconds_per_liquidity_outside_x_128: U256,
    pub seconds_outside: u32,
    pub initialized: bool,
}

impl AutomatedMarketMaker for UniswapV3Pool {
    fn address(&self) -> Address {
        self.address
    }

    fn sync_events(&self) -> Vec<B256> {
        vec![
            IUniswapV3PoolEvents::Mint::SIGNATURE_HASH,
            IUniswapV3PoolEvents::Burn::SIGNATURE_HASH,
            IUniswapV3PoolEvents::Swap::SIGNATURE_HASH,
        ]
    }

    fn sync(&mut self, log: &Log) -> Result<(), AMMError> {
        let event_signature = log.topics()[0];
        match event_signature {
            IUniswapV3PoolEvents::Swap::SIGNATURE_HASH => {
                let swap_event = IUniswapV3PoolEvents::Swap::decode_log(log.as_ref())?;

                self.sqrt_price = swap_event.sqrtPriceX96.to();
                self.liquidity = swap_event.liquidity;
                self.tick = swap_event.tick.unchecked_into();

                info!(
                    target = "amms::uniswap_v3::sync",
                    address = ?self.address,
                    sqrt_price = ?self.sqrt_price,
                    liquidity = ?self.liquidity,
                    tick = ?self.tick,
                    "Swap"
                );
            }
            IUniswapV3PoolEvents::Mint::SIGNATURE_HASH => {
                let mint_event = IUniswapV3PoolEvents::Mint::decode_log(log.as_ref())?;

                self.modify_position(
                    mint_event.tickLower.unchecked_into(),
                    mint_event.tickUpper.unchecked_into(),
                    mint_event.amount as i128,
                )?;

                info!(
                    target = "amms::uniswap_v3::sync",
                    address = ?self.address,
                    sqrt_price = ?self.sqrt_price,
                    liquidity = ?self.liquidity,
                    tick = ?self.tick,
                    "Mint"
                );
            }
            IUniswapV3PoolEvents::Burn::SIGNATURE_HASH => {
                let burn_event = IUniswapV3PoolEvents::Burn::decode_log(log.as_ref())?;

                self.modify_position(
                    burn_event.tickLower.unchecked_into(),
                    burn_event.tickUpper.unchecked_into(),
                    -(burn_event.amount as i128),
                )?;

                info!(
                    target = "amms::uniswap_v3::sync",
                    address = ?self.address,
                    sqrt_price = ?self.sqrt_price,
                    liquidity = ?self.liquidity,
                    tick = ?self.tick,
                    "Burn"
                );
            }
            _ => {
                return Err(AMMError::UnrecognizedEventSignature(event_signature));
            }
        }

        Ok(())
    }

    fn simulate_swap(
        &self,
        base_token: Address,
        _quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if amount_in.is_zero() {
            return Ok(U256::ZERO);
        }

        let zero_for_one = base_token == self.token_a.address;

        // Set sqrt_price_limit_x_96 to the max or min sqrt price in the pool depending on zero_for_one
        let sqrt_price_limit_x_96 = if zero_for_one {
            MIN_SQRT_RATIO + U256_1
        } else {
            MAX_SQRT_RATIO - U256_1
        };

        // Initialize a mutable state state struct to hold the dynamic simulated state of the pool
        let mut current_state = CurrentState {
            sqrt_price_x_96: self.sqrt_price, // Active price on the pool
            amount_calculated: I256::ZERO,    // Amount of token_out that has been calculated
            amount_specified_remaining: I256::from_raw(amount_in), // Amount of token_in that has not been swapped
            tick: self.tick,                                       // Current i24 tick of the pool
            liquidity: self.liquidity, // Current available liquidity in the tick range
        };

        while current_state.amount_specified_remaining != I256::ZERO
            && current_state.sqrt_price_x_96 != sqrt_price_limit_x_96
        {
            // Initialize a new step struct to hold the dynamic state of the pool at each step
            let mut step = StepComputations {
                // Set the sqrt_price_start_x_96 to the current sqrt_price_x_96
                sqrt_price_start_x_96: current_state.sqrt_price_x_96,
                ..Default::default()
            };

            // Get the next tick from the current tick
            (step.tick_next, step.initialized) =
                uniswap_v3_math::tick_bitmap::next_initialized_tick_within_one_word(
                    &self.tick_bitmap,
                    current_state.tick,
                    self.tick_spacing,
                    zero_for_one,
                )
                .map_err(UniswapV3Error::from)?;

            // ensure that we do not overshoot the min/max tick, as the tick bitmap is not aware of these bounds
            // Note: this could be removed as we are clamping in the batch contract
            step.tick_next = step.tick_next.clamp(MIN_TICK, MAX_TICK);

            // Get the next sqrt price from the input amount
            step.sqrt_price_next_x96 =
                uniswap_v3_math::tick_math::get_sqrt_ratio_at_tick(step.tick_next)
                    .map_err(UniswapV3Error::from)?;

            // Target spot price
            let swap_target_sqrt_ratio = if zero_for_one {
                if step.sqrt_price_next_x96 < sqrt_price_limit_x_96 {
                    sqrt_price_limit_x_96
                } else {
                    step.sqrt_price_next_x96
                }
            } else if step.sqrt_price_next_x96 > sqrt_price_limit_x_96 {
                sqrt_price_limit_x_96
            } else {
                step.sqrt_price_next_x96
            };

            // Compute swap step and update the current state
            (
                current_state.sqrt_price_x_96,
                step.amount_in,
                step.amount_out,
                step.fee_amount,
            ) = uniswap_v3_math::swap_math::compute_swap_step(
                current_state.sqrt_price_x_96,
                swap_target_sqrt_ratio,
                current_state.liquidity,
                current_state.amount_specified_remaining,
                self.fee,
            )
            .map_err(UniswapV3Error::from)?;

            // Decrement the amount remaining to be swapped and amount received from the step
            current_state.amount_specified_remaining = current_state
                .amount_specified_remaining
                .overflowing_sub(I256::from_raw(
                    step.amount_in.overflowing_add(step.fee_amount).0,
                ))
                .0;

            current_state.amount_calculated -= I256::from_raw(step.amount_out);

            // TODO: adjust for fee protocol

            // If the price moved all the way to the next price, recompute the liquidity change for the next iteration
            if current_state.sqrt_price_x_96 == step.sqrt_price_next_x96 {
                if step.initialized {
                    let mut liquidity_net = if let Some(info) = self.ticks.get(&step.tick_next) {
                        info.liquidity_net
                    } else {
                        0
                    };

                    // we are on a tick boundary, and the next tick is initialized, so we must charge a protocol fee
                    if zero_for_one {
                        liquidity_net = -liquidity_net;
                    }

                    current_state.liquidity = if liquidity_net < 0 {
                        if current_state.liquidity < (-liquidity_net as u128) {
                            return Err(UniswapV3Error::LiquidityUnderflow.into());
                        } else {
                            current_state.liquidity - (-liquidity_net as u128)
                        }
                    } else {
                        current_state.liquidity + (liquidity_net as u128)
                    };
                }
                // Increment the current tick
                current_state.tick = if zero_for_one {
                    step.tick_next.wrapping_sub(1)
                } else {
                    step.tick_next
                }
                // If the current_state sqrt price is not equal to the step sqrt price, then we are not on the same tick.
                // Update the current_state.tick to the tick at the current_state.sqrt_price_x_96
            } else if current_state.sqrt_price_x_96 != step.sqrt_price_start_x_96 {
                current_state.tick = uniswap_v3_math::tick_math::get_tick_at_sqrt_ratio(
                    current_state.sqrt_price_x_96,
                )
                .map_err(UniswapV3Error::from)?;
            }
        }

        let amount_out = (-current_state.amount_calculated).into_raw();

        tracing::trace!(?amount_out);

        Ok(amount_out)
    }

    fn simulate_swap_mut(
        &mut self,
        base_token: Address,
        _quote_token: Address,
        amount_in: U256,
    ) -> Result<U256, AMMError> {
        if amount_in.is_zero() {
            return Ok(U256::ZERO);
        }

        let zero_for_one = base_token == self.token_a.address;

        // Set sqrt_price_limit_x_96 to the max or min sqrt price in the pool depending on zero_for_one
        let sqrt_price_limit_x_96 = if zero_for_one {
            MIN_SQRT_RATIO + U256_1
        } else {
            MAX_SQRT_RATIO - U256_1
        };

        // Initialize a mutable state state struct to hold the dynamic simulated state of the pool
        let mut current_state = CurrentState {
            // Active price on the pool
            sqrt_price_x_96: self.sqrt_price,
            // Amount of token_out that has been calculated
            amount_calculated: I256::ZERO,
            // Amount of token_in that has not been swapped
            amount_specified_remaining: I256::from_raw(amount_in),
            // Current i24 tick of the pool
            tick: self.tick,
            // Current available liquidity in the tick range
            liquidity: self.liquidity,
        };

        while current_state.amount_specified_remaining != I256::ZERO
            && current_state.sqrt_price_x_96 != sqrt_price_limit_x_96
        {
            // Initialize a new step struct to hold the dynamic state of the pool at each step
            let mut step = StepComputations {
                // Set the sqrt_price_start_x_96 to the current sqrt_price_x_96
                sqrt_price_start_x_96: current_state.sqrt_price_x_96,
                ..Default::default()
            };

            // Get the next tick from the current tick
            (step.tick_next, step.initialized) =
                uniswap_v3_math::tick_bitmap::next_initialized_tick_within_one_word(
                    &self.tick_bitmap,
                    current_state.tick,
                    self.tick_spacing,
                    zero_for_one,
                )
                .map_err(UniswapV3Error::from)?;

            // ensure that we do not overshoot the min/max tick, as the tick bitmap is not aware of these bounds
            // Note: this could be removed as we are clamping in the batch contract
            step.tick_next = step.tick_next.clamp(MIN_TICK, MAX_TICK);

            // Get the next sqrt price from the input amount
            step.sqrt_price_next_x96 =
                uniswap_v3_math::tick_math::get_sqrt_ratio_at_tick(step.tick_next)
                    .map_err(UniswapV3Error::from)?;

            // Target spot price
            let swap_target_sqrt_ratio = if zero_for_one {
                if step.sqrt_price_next_x96 < sqrt_price_limit_x_96 {
                    sqrt_price_limit_x_96
                } else {
                    step.sqrt_price_next_x96
                }
            } else if step.sqrt_price_next_x96 > sqrt_price_limit_x_96 {
                sqrt_price_limit_x_96
            } else {
                step.sqrt_price_next_x96
            };

            // Compute swap step and update the current state
            (
                current_state.sqrt_price_x_96,
                step.amount_in,
                step.amount_out,
                step.fee_amount,
            ) = uniswap_v3_math::swap_math::compute_swap_step(
                current_state.sqrt_price_x_96,
                swap_target_sqrt_ratio,
                current_state.liquidity,
                current_state.amount_specified_remaining,
                self.fee,
            )
            .map_err(UniswapV3Error::from)?;

            // Decrement the amount remaining to be swapped and amount received from the step
            current_state.amount_specified_remaining = current_state
                .amount_specified_remaining
                .overflowing_sub(I256::from_raw(
                    step.amount_in.overflowing_add(step.fee_amount).0,
                ))
                .0;

            current_state.amount_calculated -= I256::from_raw(step.amount_out);

            // If the price moved all the way to the next price, recompute the liquidity change for the next iteration
            if current_state.sqrt_price_x_96 == step.sqrt_price_next_x96 {
                if step.initialized {
                    let mut liquidity_net = if let Some(info) = self.ticks.get(&step.tick_next) {
                        info.liquidity_net
                    } else {
                        0
                    };

                    // we are on a tick boundary, and the next tick is initialized, so we must charge a protocol fee
                    if zero_for_one {
                        liquidity_net = -liquidity_net;
                    }

                    current_state.liquidity = if liquidity_net < 0 {
                        if current_state.liquidity < (-liquidity_net as u128) {
                            return Err(AMMError::from(UniswapV3Error::LiquidityUnderflow));
                        } else {
                            current_state.liquidity - (-liquidity_net as u128)
                        }
                    } else {
                        current_state.liquidity + (liquidity_net as u128)
                    };
                }
                // Increment the current tick
                current_state.tick = if zero_for_one {
                    step.tick_next.wrapping_sub(1)
                } else {
                    step.tick_next
                }
                // If the current_state sqrt price is not equal to the step sqrt price, then we are not on the same tick.
                // Update the current_state.tick to the tick at the current_state.sqrt_price_x_96
            } else if current_state.sqrt_price_x_96 != step.sqrt_price_start_x_96 {
                current_state.tick = uniswap_v3_math::tick_math::get_tick_at_sqrt_ratio(
                    current_state.sqrt_price_x_96,
                )
                .map_err(UniswapV3Error::from)?;
            }
        }

        // Update the pool state
        self.liquidity = current_state.liquidity;
        self.sqrt_price = current_state.sqrt_price_x_96;
        self.tick = current_state.tick;

        let amount_out = (-current_state.amount_calculated).into_raw();

        tracing::trace!(?amount_out);

        Ok(amount_out)
    }

    fn tokens(&self) -> Vec<Address> {
        vec![self.token_a.address, self.token_b.address]
    }

    fn calculate_price(&self, base_token: Address, _quote_token: Address) -> Result<f64, AMMError> {
        let tick = uniswap_v3_math::tick_math::get_tick_at_sqrt_ratio(self.sqrt_price)
            .map_err(UniswapV3Error::from)?;
        let shift = self.token_a.decimals as i8 - self.token_b.decimals as i8;

        let price = match shift.cmp(&0) {
            Ordering::Less => 1.0001_f64.powi(tick) / 10_f64.powi(-shift as i32),
            Ordering::Greater => 1.0001_f64.powi(tick) * 10_f64.powi(shift as i32),
            Ordering::Equal => 1.0001_f64.powi(tick),
        };

        if base_token == self.token_a.address {
            Ok(price)
        } else {
            Ok(1.0 / price)
        }
    }

    async fn init<N, P>(mut self, block_number: BlockId, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let pool = IUniswapV3Pool::new(self.address, provider.clone());

        // Get pool data
        self.tick_spacing = pool.tickSpacing().call().await?.as_i32();
        self.fee = pool.fee().call().await?.to::<u32>();

        // Get tokens
        self.token_a = Token::new(pool.token0().call().await?, provider.clone()).await?;
        self.token_b = Token::new(pool.token1().call().await?, provider.clone()).await?;

        let mut pool = vec![self.into()];
        UniswapV3Factory::sync_slot_0(&mut pool, block_number, provider.clone(), None).await?;
        UniswapV3Factory::sync_token_decimals(&mut pool, provider.clone(), None).await?;
        UniswapV3Factory::sync_tick_bitmaps(&mut pool, block_number, provider.clone(), None)
            .await?;
        UniswapV3Factory::sync_tick_data(&mut pool, block_number, provider.clone(), None).await?;

        let AMM::UniswapV3Pool(pool) = pool[0].to_owned() else {
            unreachable!()
        };

        Ok(pool)
    }

    fn token0(&self) -> Token {
        self.token_a.clone()
    }

    fn token1(&self) -> Token {
        self.token_b.clone()
    }

    fn amm_type(&self) -> AMMType {
        self.amm_type
    }

    fn swap_type(&self) -> SwapType {
        self.swap_type
    }

    fn flash_type(&self) -> FlashType {
        self.flash_type
    }
}

impl UniswapV3Pool {
    // Create a new, unsynced UniswapV3 pool
    pub fn new(
        address: Address,
        amm_type: AMMType,
        swap_type: SwapType,
        flash_type: FlashType,
    ) -> Self {
        Self {
            address,
            amm_type,
            swap_type,
            flash_type,
            ..Default::default()
        }
    }

    /// Modifies a positions liquidity in the pool.
    pub fn modify_position(
        &mut self,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
    ) -> Result<(), AMMError> {
        //We are only using this function when a mint or burn event is emitted,
        //therefore we do not need to checkTicks as that has happened before the event is emitted
        self.update_position(tick_lower, tick_upper, liquidity_delta)?;

        if liquidity_delta != 0 {
            //if the tick is between the tick lower and tick upper, update the liquidity between the ticks
            if self.tick >= tick_lower && self.tick < tick_upper {
                self.liquidity = if liquidity_delta < 0 {
                    self.liquidity - ((-liquidity_delta) as u128)
                } else {
                    self.liquidity + (liquidity_delta as u128)
                }
            }
        }

        Ok(())
    }

    pub fn update_position(
        &mut self,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
    ) -> Result<(), AMMError> {
        let mut flipped_lower = false;
        let mut flipped_upper = false;

        if liquidity_delta != 0 {
            flipped_lower = self.update_tick(tick_lower, liquidity_delta, false)?;
            flipped_upper = self.update_tick(tick_upper, liquidity_delta, true)?;
            if flipped_lower {
                self.flip_tick(tick_lower, self.tick_spacing);
            }
            if flipped_upper {
                self.flip_tick(tick_upper, self.tick_spacing);
            }
        }

        if liquidity_delta < 0 {
            if flipped_lower {
                self.ticks.remove(&tick_lower);
            }

            if flipped_upper {
                self.ticks.remove(&tick_upper);
            }
        }

        Ok(())
    }

    pub fn update_tick(
        &mut self,
        tick: i32,
        liquidity_delta: i128,
        upper: bool,
    ) -> Result<bool, AMMError> {
        let info = self.ticks.entry(tick).or_default();

        let liquidity_gross_before = info.liquidity_gross;

        let liquidity_gross_after = if liquidity_delta < 0 {
            liquidity_gross_before - ((-liquidity_delta) as u128)
        } else {
            liquidity_gross_before + (liquidity_delta as u128)
        };

        // we do not need to check if liqudity_gross_after > maxLiquidity because we are only calling update tick on a burn or mint log.
        // this should already be validated when a log is
        let flipped = (liquidity_gross_after == 0) != (liquidity_gross_before == 0);

        if liquidity_gross_before == 0 {
            info.initialized = true;
        }

        info.liquidity_gross = liquidity_gross_after;

        info.liquidity_net = if upper {
            info.liquidity_net - liquidity_delta
        } else {
            info.liquidity_net + liquidity_delta
        };

        Ok(flipped)
    }

    pub fn flip_tick(&mut self, tick: i32, tick_spacing: i32) {
        let (word_pos, bit_pos) = uniswap_v3_math::tick_bitmap::position(tick / tick_spacing);
        let mask = U256::from(1) << bit_pos;

        if let Some(word) = self.tick_bitmap.get_mut(&word_pos) {
            *word ^= mask;
        } else {
            self.tick_bitmap.insert(word_pos, mask);
        }
    }

    pub fn swap_calldata(
        &self,
        recipient: Address,
        zero_for_one: bool,
        amount_specified: I256,
        sqrt_price_limit_x_96: U256,
        calldata: Vec<u8>,
    ) -> Result<Bytes, AMMError> {
        Ok(IUniswapV3Pool::swapCall {
            recipient,
            zeroForOne: zero_for_one,
            amountSpecified: amount_specified,
            sqrtPriceLimitX96: sqrt_price_limit_x_96.to(),
            data: calldata.into(),
        }
        .abi_encode()
        .into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash, PartialEq, Eq)]
pub struct UniswapV3Factory {
    pub address: Address,
    pub creation_block: u64,
    pub sync_step: u64,
    pub amm_type: AMMType,
    pub swap_type: SwapType,
    pub flash_type: FlashType,
}

impl UniswapV3Factory {
    pub fn new(
        address: Address,
        creation_block: u64,
        sync_step: u64,
        amm_type: AMMType,
        swap_type: SwapType,
        flash_type: FlashType,
    ) -> Self {
        UniswapV3Factory {
            address,
            creation_block,
            sync_step,
            amm_type,
            swap_type,
            flash_type,
        }
    }

    pub async fn get_all_pools<N, P>(
        &self,
        block_number: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let disc_filter = Filter::new()
            .event_signature(FilterSet::from(vec![self.pool_creation_event()]))
            .address(vec![self.address()]);

        let sync_provider = provider.clone();
        let mut futures = FuturesUnordered::new();

        let mut latest_block = self.creation_block;
        let mut cur_progress = 0;

        pb.iter()
            .for_each(|f| f.set_length(block_number.as_u64().unwrap() - self.creation_block + 1));

        while latest_block < block_number.as_u64().unwrap_or_default() {
            let mut block_filter = disc_filter.clone();
            let from_block = latest_block;
            let to_block =
                (from_block + self.sync_step).min(block_number.as_u64().unwrap_or_default());

            block_filter = block_filter.from_block(from_block);
            block_filter = block_filter.to_block(to_block);

            let sync_provider = sync_provider.clone();

            futures.push(async move { sync_provider.get_logs(&block_filter).await });

            latest_block = to_block + 1;
        }

        let mut pools = vec![];
        while let Some(res) = futures.next().await {
            cur_progress += self.sync_step;
            pb.iter().for_each(|f| f.set_position(cur_progress));
            let logs = res?;

            for log in logs {
                pools.push(self.create_pool(log)?);
            }
        }
        pb.iter().for_each(|f| {
            finish_progress!(f);
        });

        Ok(pools)
    }

    pub async fn sync_all_pools<N, P>(
        mut pools: Vec<AMM>,
        block_number: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        UniswapV3Factory::sync_fee(&mut pools, block_number, provider.clone()).await;
        UniswapV3Factory::sync_slot_0(&mut pools, block_number, provider.clone(), pb).await?;
        let token_decimals =
            UniswapV3Factory::sync_token_decimals(&mut pools, provider.clone(), pb).await?;

        pools = pools
            .par_drain(..)
            .filter(|pool| match pool {
                AMM::UniswapV3Pool(uv3_pool) => {
                    token_decimals.contains_key(&uv3_pool.token_a.address)
                        && token_decimals.contains_key(&uv3_pool.token_b.address)
                }
                _ => true,
            })
            .collect();

        UniswapV3Factory::sync_tick_bitmaps(&mut pools, block_number, provider.clone(), pb).await?;
        UniswapV3Factory::sync_tick_data(&mut pools, block_number, provider.clone(), pb).await?;

        Ok(pools)
    }

    /// Reads `fee()` of every `VeloSlipstream` pool (the creation event has no fee) at
    /// `block_number`, at most `SYNC_FEE_CONCURRENCY` requests at a time. A pool whose `fee()`
    /// call fails is dropped (warn), the other pools are not affected. Other pool types are
    /// left untouched.
    async fn sync_fee<N, P>(pools: &mut Vec<AMM>, block_number: BlockId, provider: P)
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        const SYNC_FEE_CONCURRENCY: usize = 32;
        let targets = pools
            .iter()
            .filter_map(|pool| match pool {
                AMM::UniswapV3Pool(p) if p.amm_type == AMMType::VeloSlipstream => Some(p.address),
                _ => None,
            })
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return;
        }
        let results = futures::stream::iter(targets)
            .map(|address| {
                let provider = provider.clone();
                async move {
                    let fee = IUniswapV3Pool::new(address, provider)
                        .fee()
                        .block(block_number)
                        .call()
                        .await;
                    (address, fee)
                }
            })
            .buffer_unordered(SYNC_FEE_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;
        let mut fees = HashMap::new();
        for (address, fee) in results {
            match fee {
                Ok(fee) => {
                    fees.insert(address, fee.to::<u32>());
                }
                Err(e) => warn!(
                    target = "amms::uniswap_v3::sync",
                    ?address,
                    error = %e,
                    "Slipstream fee() failed, dropping pool"
                ),
            }
        }
        pools.retain_mut(|pool| match pool {
            AMM::UniswapV3Pool(p) if p.amm_type == AMMType::VeloSlipstream => {
                match fees.get(&p.address) {
                    Some(fee) => {
                        p.fee = *fee;
                        true
                    }
                    None => false,
                }
            }
            _ => true,
        });
    }

    async fn sync_token_decimals<N, P>(
        pools: &mut [AMM],
        provider: P,
        _pb: Option<&ProgressBar>,
    ) -> Result<HashMap<Address, (u8, String)>, BatchContractError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        // Get all token decimals
        let mut tokens = HashSet::new();
        for pool in pools.iter() {
            for token in pool.tokens() {
                tokens.insert(token);
            }
        }
        let token_decimals = get_token_decimals(tokens.into_iter().collect(), provider).await?;

        // Set token decimals
        for pool in pools.iter_mut() {
            let AMM::UniswapV3Pool(uniswap_v3_pool) = pool else {
                unreachable!()
            };

            if let Some(info) = token_decimals.get(&uniswap_v3_pool.token_a.address) {
                uniswap_v3_pool.token_a.decimals = info.0;
                uniswap_v3_pool.token_a.symbol = info.1.clone();
            }

            if let Some(info) = token_decimals.get(&uniswap_v3_pool.token_b.address) {
                uniswap_v3_pool.token_b.decimals = info.0;
                uniswap_v3_pool.token_b.symbol = info.1.clone();
            }
        }

        Ok(token_decimals)
    }

    async fn sync_slot_0<N, P>(
        pools: &mut [AMM],
        block_number: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        pb.iter().for_each(|f| {
            f.reset();
            f.set_length(pools.len() as u64);
            f.set_message("sync_slot_0 AMM");
        });
        let mut cur_progress = 0;
        let step = 76;

        let mut futures = FuturesUnordered::new();
        pools.chunks_mut(step).for_each(|group| {
            let provider = provider.clone();
            let pool_addresses = group
                .iter_mut()
                .map(|pool| pool.address())
                .collect::<Vec<_>>();

            futures.push(async move {
                Ok::<(&mut [AMM], Bytes), AMMError>((
                    group,
                    GetUniswapV3PoolSlot0BatchRequest::deploy_builder(provider, pool_addresses)
                        .call_raw()
                        .block(block_number)
                        .await?,
                ))
            });
        });

        while let Some(res) = futures.next().await {
            let (pools, return_data) = res?;
            cur_progress += pools.len();
            pb.iter().for_each(|f| {
                update_progress!(f, cur_progress);
            });
            let return_data = <Vec<(i32, u128, U256)> as SolValue>::abi_decode(&return_data)?;

            for (slot_0_data, pool) in return_data.iter().zip(pools.iter_mut()) {
                let AMM::UniswapV3Pool(ref mut uv3_pool) = pool else {
                    unreachable!()
                };

                uv3_pool.tick = slot_0_data.0;
                uv3_pool.liquidity = slot_0_data.1;
                uv3_pool.sqrt_price = slot_0_data.2;
            }
        }

        pb.iter().for_each(|f| {
            finish_progress!(f);
        });

        Ok(())
    }

    async fn sync_tick_bitmaps<N, P>(
        pools: &mut [AMM],
        block_number: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        pb.iter().for_each(|f| {
            f.reset();
            f.set_message("Sync tick bitmaps AMM");
            f.set_length(pools.len() as u64);
        });
        let mut futures: FuturesUnordered<BoxFuture<'_, _>> = FuturesUnordered::new();
        let ranges = pools.iter().map(|pool| {
            let AMM::UniswapV3Pool(uniswap_v3_pool) = pool else {
                unreachable!()
            };
            (uniswap_v3_pool.address, uniswap_v3_pool.tick_spacing)
        });
        for calldata in plan_tick_bitmap_batches(ranges) {
            let provider = provider.clone();
            let pool_info = calldata.iter().map(|info| info.pool).collect::<Vec<_>>();
            futures.push(Box::pin(async move {
                Ok::<(Vec<Address>, Bytes), AMMError>((
                    pool_info,
                    GetUniswapV3PoolTickBitmapBatchRequest::deploy_builder(provider, calldata)
                        .call_raw()
                        .block(block_number)
                        .await?,
                ))
            }));
        }

        let mut pool_set = pools
            .iter_mut()
            .map(|pool| (pool.address(), pool))
            .collect::<HashMap<Address, &mut AMM>>();

        let mut pool_progress = HashSet::<Address>::new();

        while let Some(res) = futures.next().await {
            let (pools, return_data) = res?;
            let return_data = <Vec<Vec<U256>> as SolValue>::abi_decode(&return_data)?;
            pool_progress.extend(&pools);
            pb.iter().for_each(|f| {
                update_progress!(f, pool_progress.len() as u64);
            });

            for (tick_bitmaps, pool_address) in return_data.iter().zip(pools.iter()) {
                let pool = pool_set.get_mut(pool_address).unwrap();

                let AMM::UniswapV3Pool(ref mut uv3_pool) = pool else {
                    unreachable!()
                };

                for chunk in tick_bitmaps.chunks_exact(2) {
                    let word_pos = I256::from_raw(chunk[0]).as_i16();
                    let tick_bitmap = chunk[1];

                    uv3_pool.tick_bitmap.insert(word_pos, tick_bitmap);
                }
            }
        }

        pb.iter().for_each(|f| {
            finish_progress!(f);
        });

        Ok(())
    }

    // TODO: Clean this function up
    async fn sync_tick_data<N, P>(
        pools: &mut [AMM],
        block_number: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> Result<(), AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let pool_ticks = pools
            .par_iter()
            .filter_map(|pool| {
                if let AMM::UniswapV3Pool(uniswap_v3_pool) = pool {
                    let min_word = tick_to_word(MIN_TICK, uniswap_v3_pool.tick_spacing);
                    let max_word = tick_to_word(MAX_TICK, uniswap_v3_pool.tick_spacing);

                    let initialized_ticks: Vec<Signed<24, 1>> = (min_word..=max_word)
                        // Filter out empty bitmaps
                        .filter_map(|word_pos| {
                            uniswap_v3_pool
                                .tick_bitmap
                                .get(&(word_pos as i16))
                                .filter(|&bitmap| *bitmap != U256::ZERO)
                                .map(|&bitmap| (word_pos, bitmap))
                        })
                        // Get tick index for non zero bitmaps
                        .flat_map(|(word_pos, bitmap)| {
                            (0..256)
                                .filter(move |i| {
                                    (bitmap & (U256::from(1) << U256::from(*i))) != U256::ZERO
                                })
                                .map(move |i| {
                                    let tick_index =
                                        (word_pos * 256 + i) * uniswap_v3_pool.tick_spacing;

                                    // TODO: update to use from be bytes or similar
                                    Signed::<24, 1>::from_str(&tick_index.to_string()).unwrap()
                                })
                        })
                        .collect();

                    // Only return pools with non-empty initialized ticks
                    if !initialized_ticks.is_empty() {
                        Some((
                            uniswap_v3_pool.address,
                            uniswap_v3_pool.amm_type == AMMType::VeloSlipstream,
                            initialized_ticks,
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect::<Vec<(Address, bool, Vec<Signed<24, 1>>)>>();
        pb.iter().for_each(|f| {
            f.reset();
            f.set_message("Sync tick data AMM");
            f.set_length(pool_ticks.len() as u64);
        });

        let mut futures: FuturesUnordered<BoxFuture<'_, _>> = FuturesUnordered::new();
        // Slipstream pools use their own contract (different `ticks(int24)` layout), the
        // others keep the original one. Batches never mix the two kinds.
        let (slipstream_ticks, other_ticks): (Vec<_>, Vec<_>) = pool_ticks
            .into_iter()
            .partition(|(_, is_slipstream, _)| *is_slipstream);
        for batch in plan_tick_data_batches(other_ticks) {
            let provider = provider.clone();
            futures.push(Box::pin(async move {
                let calldata = batch
                    .iter()
                    .map(|(pool, ticks)| TickDataInfo {
                        pool: *pool,
                        ticks: ticks.clone(),
                    })
                    .collect::<Vec<_>>();
                let data = GetUniswapV3PoolTickDataBatchRequest::deploy_builder(provider, calldata)
                    .call_raw()
                    .block(block_number)
                    .await?;
                Ok::<(Vec<(Address, Vec<Signed<24, 1>>)>, Bytes), AMMError>((batch, data))
            }));
        }
        for batch in plan_tick_data_batches(slipstream_ticks) {
            let provider = provider.clone();
            futures.push(Box::pin(async move {
                let calldata = batch
                    .iter()
                    .map(
                        |(pool, ticks)| GetSlipstreamPoolTickDataBatchRequest::TickDataInfo {
                            pool: *pool,
                            ticks: ticks.clone(),
                        },
                    )
                    .collect::<Vec<_>>();
                let data =
                    GetSlipstreamPoolTickDataBatchRequest::deploy_builder(provider, calldata)
                        .call_raw()
                        .block(block_number)
                        .await?;
                Ok::<(Vec<(Address, Vec<Signed<24, 1>>)>, Bytes), AMMError>((batch, data))
            }));
        }

        let mut pool_set = pools
            .iter_mut()
            .map(|pool| (pool.address(), pool))
            .collect::<HashMap<Address, &mut AMM>>();
        let mut pool_progress = HashSet::<Address>::new();

        while let Some(res) = futures.next().await {
            let (tick_info, return_data) = res?;
            pool_progress.extend(tick_info.iter().map(|(pool, _)| *pool));
            pb.iter().for_each(|f| {
                update_progress!(f, pool_progress.len() as u64);
            });
            let return_data =
                <Vec<Vec<(u128, i128, U256, U256, I56, U160, u32, bool)>> as SolValue>::abi_decode(
                    &return_data,
                )?;

            for (tick_bitmaps, tick_info) in return_data.iter().zip(tick_info.iter()) {
                let pool = pool_set.get_mut(&tick_info.0).unwrap();

                let AMM::UniswapV3Pool(ref mut uv3_pool) = pool else {
                    unreachable!()
                };

                for (tick, tick_idx) in tick_bitmaps.iter().zip(tick_info.1.iter()) {
                    let info = Info {
                        liquidity_gross: tick.0,
                        liquidity_net: tick.1,
                        fee_growth_outside0_x128: tick.2,
                        fee_growth_outside1_x128: tick.3,
                        tick_cumulative_outside: tick.4,
                        seconds_per_liquidity_outside_x128: tick.5,
                        seconds_outside: tick.6,
                        initialized: tick.7,
                    };

                    uv3_pool.ticks.insert(tick_idx.as_i32(), info);
                }
            }
        }
        pb.iter().for_each(|f| {
            finish_progress!(f);
        });
        Ok(())
    }
}

/// Groups `(pool, initialized ticks)` into `ticks()` batches of at most 60 ticks, a pool's
/// ticks can span several batches.
fn plan_tick_data_batches(
    pool_ticks: Vec<(Address, bool, Vec<Signed<24, 1>>)>,
) -> Vec<Vec<(Address, Vec<Signed<24, 1>>)>> {
    let max_ticks = 60;
    let mut batches = vec![];
    let mut group_ticks = 0;
    let mut group = vec![];
    for (pool_address, _, mut ticks) in pool_ticks {
        while !ticks.is_empty() {
            let remaining_ticks = max_ticks - group_ticks;
            let selected_ticks: Vec<_> = ticks.drain(0..remaining_ticks.min(ticks.len())).collect();
            group_ticks += selected_ticks.len();
            group.push((pool_address, selected_ticks));
            if group_ticks >= max_ticks {
                group_ticks = 0;
                batches.push(std::mem::take(&mut group));
            }
        }
    }
    if !group.is_empty() {
        batches.push(group);
    }
    batches
}

/// Splits the tick bitmap words of `pools` (address, tick spacing), every word from
/// `MIN_TICK` to `MAX_TICK`, into `GetUniswapV3PoolTickBitmapBatchRequest` batches whose
/// return data fits in `MAX_CODE_SIZE`: 64 bytes for the outer array, then per entry 64 for
/// its offset and length and 64 per word (position, bitmap). A pool's range can span batches.
/// The budget is per batch: it used to be charged 64 per pool for the whole sync, went
/// negative past ~383 pools and the word loop then never ended (unbounded memory).
fn plan_tick_bitmap_batches(
    pools: impl IntoIterator<Item = (Address, i32)>,
) -> Vec<Vec<TickBitmapInfo>> {
    const UNIT: i32 = 64;
    let budget = MAX_CODE_SIZE - UNIT;
    let mut batches = vec![];
    let mut group = vec![];
    let mut remaining = budget;
    for (pool, tick_spacing) in pools {
        let mut min_word = tick_to_word(MIN_TICK, tick_spacing);
        let max_word = tick_to_word(MAX_TICK, tick_spacing);
        let mut word_range = max_word - min_word + 1;
        while word_range > 0 {
            // an entry needs its header and at least one word
            if remaining < 2 * UNIT {
                batches.push(std::mem::take(&mut group));
                remaining = budget;
            }
            remaining -= UNIT;
            let words = word_range.min(remaining / UNIT);
            group.push(TickBitmapInfo {
                pool,
                minWord: min_word as i16,
                maxWord: (min_word + words - 1) as i16,
            });
            remaining -= words * UNIT;
            min_word += words;
            word_range -= words;
        }
    }
    if !group.is_empty() {
        batches.push(group);
    }
    batches
}

fn tick_to_word(tick: i32, tick_spacing: i32) -> i32 {
    let mut compressed = tick / tick_spacing;
    if tick < 0 && tick % tick_spacing != 0 {
        compressed -= 1;
    }

    compressed >> 8
}

impl AutomatedMarketMakerFactory for UniswapV3Factory {
    type PoolVariant = UniswapV3Pool;

    fn address(&self) -> Address {
        self.address
    }

    fn pool_creation_event(&self) -> B256 {
        if self.amm_type == AMMType::VeloSlipstream {
            ICLFactory::PoolCreated::SIGNATURE_HASH
        } else {
            IUniswapV3Factory::PoolCreated::SIGNATURE_HASH
        }
    }

    fn create_pool(&self, log: Log) -> Result<AMM, AMMError> {
        if self.amm_type == AMMType::VeloSlipstream {
            let event = ICLFactory::PoolCreated::decode_log(&log.inner)?;
            return Ok(AMM::UniswapV3Pool(UniswapV3Pool {
                address: event.pool,
                token_a: event.token0.into(),
                token_b: event.token1.into(),
                // no fee in the event: filled by `sync_fee` in `sync_all_pools`
                fee: 0,
                tick_spacing: event.tickSpacing.unchecked_into(),
                amm_type: self.amm_type,
                swap_type: self.swap_type,
                flash_type: self.flash_type,
                ..Default::default()
            }));
        }
        let pool_created_event: alloy::primitives::Log<IUniswapV3Factory::PoolCreated> =
            IUniswapV3Factory::PoolCreated::decode_log(&log.inner)?;

        Ok(AMM::UniswapV3Pool(UniswapV3Pool {
            address: pool_created_event.pool,
            token_a: pool_created_event.token0.into(),
            token_b: pool_created_event.token1.into(),
            fee: pool_created_event.fee.to::<u32>(),
            tick_spacing: pool_created_event.tickSpacing.unchecked_into(),
            amm_type: self.amm_type,
            swap_type: self.swap_type,
            flash_type: self.flash_type,
            ..Default::default()
        }))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }
}

impl DiscoverySync for UniswapV3Factory {
    fn discover<N, P>(
        &self,
        to_block: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        info!(
            target = "amms::uniswap_v3::discover",
            address = ?self.address,
            "Discovering all pools"
        );

        self.get_all_pools(to_block, provider.clone(), pb)
    }

    fn sync<N, P>(
        &self,
        amms: Vec<AMM>,
        to_block: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        info!(
            target = "amms::uniswap_v3::sync",
            address = ?self.address,
            "Syncing all pools"
        );

        UniswapV3Factory::sync_all_pools(amms, to_block, provider, pb)
    }
}

#[cfg(test)]
mod test {

    use super::*;

    #[test]
    fn test_plan_tick_bitmap_batches_covers_every_word_within_the_code_size() {
        // 1000 pools: past ~383 the old per-sync budget went negative and the loop never ended
        let pools: Vec<(Address, i32)> = (0..1000u64)
            .map(|i| {
                (
                    Address::left_padding_from(&i.to_be_bytes()),
                    [1, 10, 60, 200][i as usize % 4],
                )
            })
            .collect();
        let batches = plan_tick_bitmap_batches(pools.iter().copied());
        let mut covered: HashMap<Address, Vec<(i32, i32)>> = HashMap::new();
        for batch in &batches {
            let words: i32 = batch
                .iter()
                .map(|info| i32::from(info.maxWord) - i32::from(info.minWord) + 1)
                .sum();
            assert!(64 + 64 * batch.len() as i32 + 64 * words <= MAX_CODE_SIZE);
            for info in batch {
                assert!(info.maxWord >= info.minWord);
                covered
                    .entry(info.pool)
                    .or_default()
                    .push((info.minWord.into(), info.maxWord.into()));
            }
        }
        for (pool, tick_spacing) in pools {
            let mut ranges = covered.remove(&pool).unwrap();
            ranges.sort();
            let mut next = tick_to_word(MIN_TICK, tick_spacing);
            for (min, max) in ranges {
                assert_eq!(min, next, "gap or overlap in {pool}");
                next = max + 1;
            }
            assert_eq!(next, tick_to_word(MAX_TICK, tick_spacing) + 1);
        }
    }

    use alloy::{
        primitives::{address, aliases::U24, U160, U256},
        providers::ProviderBuilder,
        rpc::client::ClientBuilder,
        transports::layers::{RetryBackoffLayer, ThrottleLayer},
    };

    sol! {
        /// Interface of the Quoter
        #[derive(Debug, PartialEq, Eq)]
        #[sol(rpc)]
        contract IQuoter {
            function quoteExactInputSingle(address tokenIn, address tokenOut,uint24 fee, uint256 amountIn, uint160 sqrtPriceLimitX96) external returns (uint256 amountOut);
        }
    }

    #[tokio::test]
    async fn test_simulate_swap_usdc_weth() -> eyre::Result<()> {
        let rpc_endpoint = std::env::var("ETHEREUM_PROVIDER")?;

        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(250))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);

        let provider = ProviderBuilder::new().connect_client(client);

        let pool = UniswapV3Pool::new(
            address!("88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640"),
            AMMType::UniswapV3,
            SwapType::V3,
            FlashType::Normal,
        )
        .init(BlockId::latest(), provider.clone())
        .await?;

        let quoter = IQuoter::new(
            address!("b27308f9f90d607463bb33ea1bebb41c27ce5ab6"),
            provider.clone(),
        );

        // Test swap from USDC to WETH
        let amount_in = U256::from(100000000); // 100 USDC
        let amount_out = pool.simulate_swap(pool.token_a.address, Address::default(), amount_in)?;

        dbg!(pool.token_a.address);
        dbg!(pool.token_b.address);
        dbg!(amount_in);
        dbg!(amount_out);
        dbg!(pool.fee);

        let expected_amount_out = quoter
            .quoteExactInputSingle(
                pool.token_a.address,
                pool.token_b.address,
                U24::from(pool.fee),
                amount_in,
                U160::ZERO,
            )
            .block(BlockId::latest())
            .call()
            .await?;

        assert_eq!(amount_out, expected_amount_out);

        let amount_in_1 = U256::from(10000000000_u64); // 10_000 USDC
        let amount_out_1 =
            pool.simulate_swap(pool.token_a.address, Address::default(), amount_in_1)?;

        let expected_amount_out_1 = quoter
            .quoteExactInputSingle(
                pool.token_a.address,
                pool.token_b.address,
                U24::from(pool.fee),
                amount_in_1,
                U160::ZERO,
            )
            .block(BlockId::latest())
            .call()
            .await?;

        assert_eq!(amount_out_1, expected_amount_out_1);

        let amount_in_2 = U256::from(10000000000000_u128); // 10_000_000 USDC
        let amount_out_2 =
            pool.simulate_swap(pool.token_a.address, Address::default(), amount_in_2)?;

        let expected_amount_out_2 = quoter
            .quoteExactInputSingle(
                pool.token_a.address,
                pool.token_b.address,
                U24::from(pool.fee),
                amount_in_2,
                U160::ZERO,
            )
            .block(BlockId::latest())
            .call()
            .await?;

        assert_eq!(amount_out_2, expected_amount_out_2);

        let amount_in_3 = U256::from(100000000000000_u128); // 100_000_000 USDC
        let amount_out_3 =
            pool.simulate_swap(pool.token_a.address, Address::default(), amount_in_3)?;

        let expected_amount_out_3 = quoter
            .quoteExactInputSingle(
                pool.token_a.address,
                pool.token_b.address,
                U24::from(pool.fee),
                amount_in_3,
                U160::ZERO,
            )
            .block(BlockId::latest())
            .call()
            .await?;

        assert_eq!(amount_out_3, expected_amount_out_3);

        // Test swap from WETH to USDC

        let amount_in = U256::from(1000000000000000000_u128); // 1 ETH
        let amount_out = pool.simulate_swap(pool.token_b.address, Address::default(), amount_in)?;
        let expected_amount_out = quoter
            .quoteExactInputSingle(
                pool.token_b.address,
                pool.token_a.address,
                U24::from(pool.fee),
                amount_in,
                U160::ZERO,
            )
            .block(BlockId::latest())
            .call()
            .await?;
        assert_eq!(amount_out, expected_amount_out);

        let amount_in_1 = U256::from(10000000000000000000_u128); // 10 ETH
        let amount_out_1 =
            pool.simulate_swap(pool.token_b.address, Address::default(), amount_in_1)?;
        let expected_amount_out_1 = quoter
            .quoteExactInputSingle(
                pool.token_b.address,
                pool.token_a.address,
                U24::from(pool.fee),
                amount_in_1,
                U160::ZERO,
            )
            .block(BlockId::latest())
            .call()
            .await?;
        assert_eq!(amount_out_1, expected_amount_out_1);

        let amount_in_2 = U256::from(100000000000000000000_u128); // 100 ETH
        let amount_out_2 =
            pool.simulate_swap(pool.token_b.address, Address::default(), amount_in_2)?;
        let expected_amount_out_2 = quoter
            .quoteExactInputSingle(
                pool.token_b.address,
                pool.token_a.address,
                U24::from(pool.fee),
                amount_in_2,
                U160::ZERO,
            )
            .block(BlockId::latest())
            .call()
            .await?;
        assert_eq!(amount_out_2, expected_amount_out_2);

        let amount_in_3 = U256::from(100000000000000000000_u128); // 100_000 ETH
        let amount_out_3 =
            pool.simulate_swap(pool.token_b.address, Address::default(), amount_in_3)?;
        let expected_amount_out_3 = quoter
            .quoteExactInputSingle(
                pool.token_b.address,
                pool.token_a.address,
                U24::from(pool.fee),
                amount_in_3,
                U160::ZERO,
            )
            .block(BlockId::latest())
            .call()
            .await?;

        assert_eq!(amount_out_3, expected_amount_out_3);

        Ok(())
    }

    #[tokio::test]
    async fn test_simulate_swap_link_weth() -> eyre::Result<()> {
        let rpc_endpoint = std::env::var("ETHEREUM_PROVIDER")?;

        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(250))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);

        let provider = ProviderBuilder::new().connect_client(client);

        let current_block = BlockId::from(provider.get_block_number().await?);

        let pool = UniswapV3Pool::new(
            address!("5d4F3C6fA16908609BAC31Ff148Bd002AA6b8c83"),
            AMMType::UniswapV3,
            SwapType::V3,
            FlashType::Normal,
        )
        .init(current_block, provider.clone())
        .await?;

        let quoter = IQuoter::new(
            address!("b27308f9f90d607463bb33ea1bebb41c27ce5ab6"),
            provider.clone(),
        );

        // Test swap LINK to WETH
        let amount_in = U256::from(1000000000000000000_u128); // 1 LINK
        let amount_out = pool.simulate_swap(pool.token_a.address, Address::default(), amount_in)?;
        let expected_amount_out = quoter
            .quoteExactInputSingle(
                pool.token_a.address,
                pool.token_b.address,
                U24::from(pool.fee),
                amount_in,
                U160::ZERO,
            )
            .block(current_block)
            .call()
            .await?;

        assert_eq!(amount_out, expected_amount_out);

        let amount_in_1 = U256::from(100000000000000000000_u128); // 100 LINK
        let amount_out_1 = pool
            .simulate_swap(pool.token_a.address, Address::default(), amount_in_1)
            .unwrap();
        let expected_amount_out_1 = quoter
            .quoteExactInputSingle(
                pool.token_a.address,
                pool.token_b.address,
                U24::from(pool.fee),
                amount_in_1,
                U160::ZERO,
            )
            .block(current_block)
            .call()
            .await?;

        assert_eq!(amount_out_1, expected_amount_out_1);

        let amount_in_2 = U256::from(10000000000000000000000_u128); // 10_000 LINK
        let amount_out_2 = pool
            .simulate_swap(pool.token_a.address, Address::default(), amount_in_2)
            .unwrap();
        let expected_amount_out_2 = quoter
            .quoteExactInputSingle(
                pool.token_a.address,
                pool.token_b.address,
                U24::from(pool.fee),
                amount_in_2,
                U160::ZERO,
            )
            .block(current_block)
            .call()
            .await?;

        assert_eq!(amount_out_2, expected_amount_out_2);

        let amount_in_3 = U256::from(10000000000000000000000_u128); // 1_000_000 LINK
        let amount_out_3 = pool
            .simulate_swap(pool.token_a.address, Address::default(), amount_in_3)
            .unwrap();
        let expected_amount_out_3 = quoter
            .quoteExactInputSingle(
                pool.token_a.address,
                pool.token_b.address,
                U24::from(pool.fee),
                amount_in_3,
                U160::ZERO,
            )
            .block(current_block)
            .call()
            .await?;

        assert_eq!(amount_out_3, expected_amount_out_3);

        // Test swap WETH to LINK

        let amount_in = U256::from(1000000000000000000_u128); // 1 ETH
        let amount_out = pool.simulate_swap(pool.token_b.address, Address::default(), amount_in)?;
        let expected_amount_out = quoter
            .quoteExactInputSingle(
                pool.token_b.address,
                pool.token_a.address,
                U24::from(pool.fee),
                amount_in,
                U160::ZERO,
            )
            .block(current_block)
            .call()
            .await?;

        assert_eq!(amount_out, expected_amount_out);

        let amount_in_1 = U256::from(10000000000000000000_u128); // 10 ETH
        let amount_out_1 =
            pool.simulate_swap(pool.token_b.address, Address::default(), amount_in_1)?;
        let expected_amount_out_1 = quoter
            .quoteExactInputSingle(
                pool.token_b.address,
                pool.token_a.address,
                U24::from(pool.fee),
                amount_in_1,
                U160::ZERO,
            )
            .block(current_block)
            .call()
            .await?;

        assert_eq!(amount_out_1, expected_amount_out_1);

        let amount_in_2 = U256::from(100000000000000000000_u128); // 100 ETH
        let amount_out_2 =
            pool.simulate_swap(pool.token_b.address, Address::default(), amount_in_2)?;
        let expected_amount_out_2 = quoter
            .quoteExactInputSingle(
                pool.token_b.address,
                pool.token_a.address,
                U24::from(pool.fee),
                amount_in_2,
                U160::ZERO,
            )
            .block(current_block)
            .call()
            .await?;
        assert_eq!(amount_out_2, expected_amount_out_2);

        let amount_in_3 = U256::from(100000000000000000000_u128); // 100_000 ETH
        let amount_out_3 =
            pool.simulate_swap(pool.token_b.address, Address::default(), amount_in_3)?;
        let expected_amount_out_3 = quoter
            .quoteExactInputSingle(
                pool.token_b.address,
                pool.token_a.address,
                U24::from(pool.fee),
                amount_in_3,
                U160::ZERO,
            )
            .block(current_block)
            .call()
            .await?;

        assert_eq!(amount_out_3, expected_amount_out_3);

        Ok(())
    }

    #[tokio::test]
    async fn test_calculate_price() -> eyre::Result<()> {
        let rpc_endpoint = std::env::var("ETHEREUM_PROVIDER")?;

        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(250))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(rpc_endpoint.parse()?);

        let provider = ProviderBuilder::new().connect_client(client);

        let block_number = BlockId::from(22000114);
        let pool = UniswapV3Pool::new(
            address!("88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640"),
            AMMType::UniswapV3,
            SwapType::V3,
            FlashType::Normal,
        )
        .init(block_number, provider.clone())
        .await?;

        let float_price_a = pool.calculate_price(pool.token_a.address, Address::default())?;
        let float_price_b = pool.calculate_price(pool.token_b.address, Address::default())?;
        assert_eq!(float_price_a, 0.00046777681145863687);
        assert_eq!(float_price_b, 2137.7716370372605);

        Ok(())
    }

    // ---- Velodrome Slipstream ----

    fn slipstream_factory() -> UniswapV3Factory {
        UniswapV3Factory::new(
            address!("7660bf2adefc687c22906112ca323d60a00358cf"),
            0,
            1000,
            AMMType::VeloSlipstream,
            SwapType::V3,
            FlashType::Normal,
        )
    }

    fn slipstream_log(token0: Address, token1: Address, tick_spacing: u64, pool: Address) -> Log {
        let word = |a: Address| B256::left_padding_from(a.as_slice());
        Log {
            inner: alloy::primitives::Log {
                address: address!("7660bf2adefc687c22906112ca323d60a00358cf"),
                data: alloy::primitives::LogData::new_unchecked(
                    vec![
                        ICLFactory::PoolCreated::SIGNATURE_HASH,
                        word(token0),
                        word(token1),
                        B256::from(U256::from(tick_spacing)),
                    ],
                    pool.into_word().0.to_vec().into(),
                ),
            },
            ..Default::default()
        }
    }

    #[test]
    fn slipstream_pool_created_topic() {
        assert_eq!(
            ICLFactory::PoolCreated::SIGNATURE_HASH,
            alloy::primitives::b256!(
                "ab0d57f0df537bb25e80245ef7748fa62353808c54d6e528a9dd20887aed9ac2"
            )
        );
    }

    #[test]
    fn slipstream_pool_creation_event_follows_amm_type() {
        let slipstream = slipstream_factory();
        assert_eq!(
            slipstream.pool_creation_event(),
            ICLFactory::PoolCreated::SIGNATURE_HASH
        );
        for amm_type in [
            AMMType::UniswapV3,
            AMMType::PancakeV3,
            AMMType::CleoV3,
            AMMType::NotSupported,
        ] {
            let factory = UniswapV3Factory::new(
                slipstream.address,
                0,
                1000,
                amm_type,
                SwapType::V3,
                FlashType::Normal,
            );
            assert_eq!(
                factory.pool_creation_event(),
                IUniswapV3Factory::PoolCreated::SIGNATURE_HASH
            );
        }
    }

    #[test]
    fn slipstream_create_pool_from_event() {
        let token0 = address!("4200000000000000000000000000000000000006");
        let token1 = address!("2d270e6886d130d724215a266106e6832161eaed");
        let pool = address!("f3c750ea813ee9e71f801d68a668fcf9f980f5f4");
        let amm = slipstream_factory()
            .create_pool(slipstream_log(token0, token1, 50, pool))
            .unwrap();
        let AMM::UniswapV3Pool(p) = amm else {
            panic!("expected a UniswapV3Pool");
        };
        assert_eq!(p.amm_type, AMMType::VeloSlipstream);
        assert_eq!(p.swap_type, SwapType::V3);
        assert_eq!(p.address, pool);
        assert_eq!(p.token_a.address, token0);
        assert_eq!(p.token_b.address, token1);
        assert_eq!(p.tick_spacing, 50);
        assert_eq!(p.fee, 0);
    }

    #[test]
    fn slipstream_amm_type_code_is_27() {
        assert_eq!(AMMType::VeloSlipstream as u8, 27);
        assert_eq!(AMMType::MantleswapV2 as u8, 26);
    }

    #[test]
    fn plan_tick_data_batches_splits_at_60_ticks() {
        let ticks = |n: i32| -> Vec<Signed<24, 1>> {
            (0..n)
                .map(|i| Signed::<24, 1>::try_from(i).unwrap())
                .collect()
        };
        let pool_a = Address::repeat_byte(1);
        let pool_b = Address::repeat_byte(2);
        let batches = plan_tick_data_batches(vec![
            (pool_a, false, ticks(100)),
            (pool_b, false, ticks(30)),
        ]);
        let sizes =
            |b: &Vec<(Address, Vec<Signed<24, 1>>)>| b.iter().map(|(_, t)| t.len()).sum::<usize>();
        assert_eq!(batches.len(), 3);
        assert_eq!(batches.iter().map(sizes).collect::<Vec<_>>(), [60, 60, 10]);
        // pool_a spans the first two batches, pool_b the last two
        assert_eq!(batches[0], vec![(pool_a, ticks(60))]);
        assert_eq!(batches[1].len(), 2);
        assert_eq!(batches[1][0].0, pool_a);
        assert_eq!(batches[1][1].0, pool_b);
        assert!(plan_tick_data_batches(vec![]).is_empty());
    }

    // Integration tests against Ink (`INK_RPC`), run with
    // `INK_RPC=... cargo test -- --ignored slipstream`. They return early when INK_RPC is unset.

    sol! {
        #[sol(rpc)]
        contract ISlipstreamPool {
            function slot0() external view returns (
                uint160 sqrtPriceX96,
                int24 tick,
                uint16 observationIndex,
                uint16 observationCardinality,
                uint16 observationCardinalityNext,
                bool unlocked
            );
            function liquidity() external view returns (uint128);
        }
    }

    fn ink_provider() -> Option<impl Provider + Clone> {
        let url = std::env::var("INK_RPC").ok()?;
        let client = ClientBuilder::default()
            .layer(ThrottleLayer::new(50))
            .layer(RetryBackoffLayer::new(5, 200, 330))
            .http(url.parse().ok()?);
        Some(ProviderBuilder::new().connect_client(client))
    }

    /// Syncs `pool` through `UniswapV3Factory::sync_all_pools` at `latest - 5` and checks it
    /// against direct calls at the same block.
    async fn check_slipstream_pool(pool: Address, expected_tick_spacing: i32) -> eyre::Result<()> {
        let Some(provider) = ink_provider() else {
            eprintln!("INK_RPC not set, skipping");
            return Ok(());
        };
        let block = provider.get_block_number().await? - 5;
        let block_id = BlockId::from(block);
        let direct = IUniswapV3Pool::new(pool, provider.clone());
        let state = ISlipstreamPool::new(pool, provider.clone());
        let token0 = direct.token0().block(block_id).call().await?;
        let token1 = direct.token1().block(block_id).call().await?;
        let tick_spacing = direct.tickSpacing().block(block_id).call().await?.as_i32();
        assert_eq!(tick_spacing, expected_tick_spacing);
        let pool_fee = direct.fee().block(block_id).call().await?.to::<u32>();
        let slot0 = state.slot0().block(block_id).call().await?;
        let liquidity = state.liquidity().block(block_id).call().await?;

        let unsynced = UniswapV3Pool {
            address: pool,
            token_a: token0.into(),
            token_b: token1.into(),
            tick_spacing,
            amm_type: AMMType::VeloSlipstream,
            swap_type: SwapType::V3,
            flash_type: FlashType::Normal,
            ..Default::default()
        };
        let synced =
            UniswapV3Factory::sync_all_pools(vec![unsynced.into()], block_id, provider, None)
                .await?;
        assert_eq!(synced.len(), 1);
        let AMM::UniswapV3Pool(p) = &synced[0] else {
            panic!("expected a UniswapV3Pool");
        };

        assert!(p.fee > 0, "fee not synced");
        assert_eq!(p.fee, pool_fee);
        assert_eq!(p.tick_spacing, expected_tick_spacing);
        assert_eq!(p.liquidity, liquidity);
        assert_eq!(p.sqrt_price, U256::from(slot0.sqrtPriceX96));
        assert_eq!(p.tick, slot0.tick.as_i32());
        assert!(
            p.ticks.values().any(|t| t.liquidity_gross > 0),
            "no tick with liquidity_gross > 0"
        );
        let active: i128 = p
            .ticks
            .iter()
            .filter(|(tick, _)| **tick <= p.tick)
            .map(|(_, info)| info.liquidity_net)
            .sum();
        assert_eq!(
            active,
            i128::try_from(p.liquidity)?,
            "sum of liquidity_net of ticks <= current tick must equal liquidity()"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore]
    async fn slipstream_sync_new_factory_pool() -> eyre::Result<()> {
        check_slipstream_pool(address!("f3c750ea813ee9e71f801d68a668fcf9f980f5f4"), 50).await
    }

    #[tokio::test]
    #[ignore]
    async fn slipstream_sync_old_factory_pool() -> eyre::Result<()> {
        check_slipstream_pool(address!("31826a86cd62c6fa12a0a8441ec4c8bcfee8a453"), 1).await
    }
}
