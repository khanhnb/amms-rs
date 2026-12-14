//! Velodrome V2 / Aerodrome classic pools (Ink `PoolFactory` `0x31832f2a…`), volatile pools only.
//!
//! A volatile pool is a constant-product pair with the Uniswap V2 interface the bot uses
//! (`swap(uint,uint,address,bytes)`, `getReserves()` whose first two words are the reserves,
//! `token0()` / `token1()`), so it is kept as a [`UniswapV2Pool`] with `amm_type: VeloV2`. What
//! differs:
//! - discovery: the factory has `allPools()` (one call) instead of `allPairs`, and creates both
//!   volatile and stable pools; stable pools (x³y + y³x curve) are skipped;
//! - fee: per pool, `factory.getFee(pool, false)` (bps of 10_000; a fee module can set custom
//!   fees), stored in the V2 unit of `UniswapV2Pool::fee` (1/100_000): `bps * 10`. The swap takes
//!   `amountIn * fee / 10_000` (rounded down) off the input, then x·y = k: never less than the
//!   Uniswap V2 formula with the same fee gives;
//! - events: `Sync(uint256,uint256)` (Uniswap V2: `Sync(uint112,uint112)`), and
//!   `PoolCreated(token0, token1, stable, pool, uint256)`.
use std::future::Future;

use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::Log,
    sol,
    sol_types::SolEvent,
};
use indicatif::ProgressBar;
use serde::{Deserialize, Serialize};
use tracing::info;

use super::{
    amm::{AMMType, FlashType, SwapType, AMM},
    error::AMMError,
    factory::{AutomatedMarketMakerFactory, DiscoverySync},
    uniswap_v2::{UniswapV2Factory, UniswapV2Pool},
};

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    contract IVeloV2Factory {
        event PoolCreated(address indexed token0, address indexed token1, bool indexed stable, address pool, uint256);
        function allPools() external view returns (address[] memory);
        function getFee(address pool, bool stable) external view returns (uint256);
    }
);

sol!(
    #[allow(missing_docs)]
    #[sol(rpc)]
    contract IVeloV2Pool {
        event Sync(uint256 reserve0, uint256 reserve1);
        function stable() external view returns (bool);
        function token0() external view returns (address);
        function token1() external view returns (address);
    }
);

/// `Sync(uint256,uint256)` of a Velodrome V2 pool.
pub const VELO_V2_SYNC: B256 = IVeloV2Pool::Sync::SIGNATURE_HASH;

/// Calls per Multicall3 batch at discovery.
const MULTICALL_CHUNK: usize = 150;

/// `getFee` (bps of 10_000) in the unit of `UniswapV2Pool::fee` (1/100_000).
pub fn fee_from_bps(bps: U256) -> Option<usize> {
    let bps: usize = bps.try_into().ok()?;
    (bps < 10_000).then_some(bps * 10)
}

#[derive(Debug, Clone, Serialize, Deserialize, Hash, PartialEq, Eq)]
pub struct VeloV2Factory {
    pub address: Address,
    /// fee of a pool created after discovery (`create_pool`), in the unit of
    /// `UniswapV2Pool::fee`; discovery reads each pool's own fee
    #[serde(default = "default_fee")]
    pub fee: usize,
    pub creation_block: u64,
    #[serde(default = "default_amm_type")]
    pub amm_type: AMMType,
    #[serde(default)]
    pub swap_type: SwapType,
    #[serde(default)]
    pub flash_type: FlashType,
}

fn default_fee() -> usize {
    300
}

fn default_amm_type() -> AMMType {
    AMMType::VeloV2
}

impl VeloV2Factory {
    pub fn new(
        address: Address,
        fee: usize,
        creation_block: u64,
        swap_type: SwapType,
        flash_type: FlashType,
    ) -> Self {
        Self {
            address,
            fee,
            creation_block,
            amm_type: AMMType::VeloV2,
            swap_type,
            flash_type,
        }
    }

    fn pool(&self, address: Address, token0: Address, token1: Address, fee: usize) -> AMM {
        AMM::UniswapV2Pool(UniswapV2Pool {
            address,
            token_a: token0.into(),
            token_b: token1.into(),
            reserve_0: 0,
            reserve_1: 0,
            fee,
            amm_type: AMMType::VeloV2,
            swap_type: self.swap_type,
            flash_type: self.flash_type,
        })
    }

    /// Every volatile pool at `block`, with its tokens and fee. A pool whose calls fail is
    /// skipped (logged).
    pub async fn get_all_pools<N, P>(
        &self,
        block: BlockId,
        provider: P,
    ) -> Result<Vec<AMM>, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let factory = IVeloV2Factory::new(self.address, provider.clone());
        let pools = factory.allPools().call().block(block).await?;
        let mut out = Vec::with_capacity(pools.len());
        let (mut stable, mut failed) = (0usize, 0usize);
        for chunk in pools.chunks(MULTICALL_CHUNK) {
            let mut stables = provider.multicall().dynamic::<IVeloV2Pool::stableCall>();
            let mut token0s = provider.multicall().dynamic::<IVeloV2Pool::token0Call>();
            let mut token1s = provider.multicall().dynamic::<IVeloV2Pool::token1Call>();
            let mut fees = provider.multicall().dynamic::<IVeloV2Factory::getFeeCall>();
            for pool in chunk {
                let p = IVeloV2Pool::new(*pool, provider.clone());
                stables = stables.add_dynamic(p.stable());
                token0s = token0s.add_dynamic(p.token0());
                token1s = token1s.add_dynamic(p.token1());
                fees = fees.add_dynamic(factory.getFee(*pool, false));
            }
            let stables = stables.block(block).aggregate3().await?;
            let token0s = token0s.block(block).aggregate3().await?;
            let token1s = token1s.block(block).aggregate3().await?;
            let fees = fees.block(block).aggregate3().await?;
            for (i, pool) in chunk.iter().enumerate() {
                match (&stables[i], &token0s[i], &token1s[i], &fees[i]) {
                    (Ok(true), ..) => stable += 1,
                    (Ok(false), Ok(token0), Ok(token1), Ok(fee)) => match fee_from_bps(*fee) {
                        Some(fee) => out.push(self.pool(*pool, *token0, *token1, fee)),
                        None => failed += 1,
                    },
                    _ => failed += 1,
                }
            }
        }
        info!(
            target = "amms::velo_v2::discover",
            address = ?self.address,
            pools = pools.len(),
            volatile = out.len(),
            stable,
            failed,
            "Discovered Velodrome V2 pools (stable pools skipped)"
        );
        Ok(out)
    }
}

impl AutomatedMarketMakerFactory for VeloV2Factory {
    type PoolVariant = UniswapV2Pool;

    fn address(&self) -> Address {
        self.address
    }

    fn pool_creation_event(&self) -> B256 {
        IVeloV2Factory::PoolCreated::SIGNATURE_HASH
    }

    fn pool_events(&self) -> Vec<B256> {
        vec![VELO_V2_SYNC]
    }

    /// A pool from its `PoolCreated` log, with the factory's default fee (its own fee is read
    /// at the next discovery, and by the bot at startup). Stable pools are an error.
    fn create_pool(&self, log: Log) -> Result<AMM, AMMError> {
        let event = IVeloV2Factory::PoolCreated::decode_log(&log.inner)?;
        if event.stable {
            return Err(AMMError::UnsupportedPool(event.pool));
        }
        Ok(self.pool(event.pool, event.token0, event.token1, self.fee))
    }

    fn creation_block(&self) -> u64 {
        self.creation_block
    }
}

impl DiscoverySync for VeloV2Factory {
    /// All volatile pools at `to_block` (like Uniswap V2, `allPools` lists every pool, so a
    /// range start is not needed).
    fn discover<N, P>(
        &self,
        to_block: BlockId,
        provider: P,
        _pb: Option<&ProgressBar>,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        self.get_all_pools(to_block, provider)
    }

    /// Tokens (decimals, symbols) and reserves: the Uniswap V2 batch reader works on these
    /// pools (`token0`, `token1`, `getReserves`).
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
        UniswapV2Factory::sync_all_pools(amms, to_block, provider, pb)
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{address, keccak256, Bytes, LogData};

    use super::*;
    use crate::amms::amm::AutomatedMarketMaker;

    fn factory() -> VeloV2Factory {
        VeloV2Factory::new(
            address!("31832f2a97Fd20664D76Cc421207669b55CE4BC0"),
            300,
            3_352_770,
            SwapType::V2,
            FlashType::Normal,
        )
    }

    #[test]
    fn event_signatures() {
        assert_eq!(
            VELO_V2_SYNC,
            keccak256("Sync(uint256,uint256)"),
            "Velodrome V2 Sync"
        );
        assert_eq!(
            factory().pool_creation_event(),
            keccak256("PoolCreated(address,address,bool,address,uint256)")
        );
        assert_eq!(factory().pool_events(), vec![VELO_V2_SYNC]);
    }

    #[test]
    fn fee_is_kept_in_the_v2_unit() {
        assert_eq!(fee_from_bps(U256::from(30)), Some(300));
        assert_eq!(fee_from_bps(U256::from(0)), Some(0));
        assert_eq!(fee_from_bps(U256::from(10_000)), None);
    }

    fn created_log(stable: bool) -> Log {
        let token0 = address!("4200000000000000000000000000000000000006");
        let token1 = address!("d642b49d10cc6e1bc1c6945725667c35e0875f22");
        let pool = address!("4e15b78e1652c73ad625e095c4501d29d9a44697");
        let data =
            Bytes::from([pool.into_word().to_vec(), U256::from(1).to_be_bytes_vec()].concat());
        Log {
            inner: alloy::primitives::Log {
                address: factory().address,
                data: LogData::new_unchecked(
                    vec![
                        factory().pool_creation_event(),
                        token0.into_word(),
                        token1.into_word(),
                        B256::from(U256::from(stable as u8)),
                    ],
                    data,
                ),
            },
            ..Default::default()
        }
    }

    #[test]
    fn create_pool_keeps_volatile_pools_only() {
        let AMM::UniswapV2Pool(pool) = factory().create_pool(created_log(false)).unwrap() else {
            panic!("not a V2 pool");
        };
        assert_eq!(
            pool.address,
            address!("4e15b78e1652c73ad625e095c4501d29d9a44697")
        );
        assert_eq!(pool.amm_type, AMMType::VeloV2);
        assert_eq!(pool.fee, 300);
        assert_eq!(pool.sync_events(), vec![VELO_V2_SYNC]);
        assert!(factory().create_pool(created_log(true)).is_err());
    }

    #[test]
    fn factory_config_deserializes_with_defaults() {
        let f: VeloV2Factory = serde_json::from_value(serde_json::json!({
            "address": "0x31832f2a97Fd20664D76Cc421207669b55CE4BC0",
            "creation_block": 3352770,
            "swap_type": "V2",
            "flash_type": "Normal"
        }))
        .unwrap();
        assert_eq!(f, factory());
    }
}
