use super::{amm::Variant, uniswap_v2::UniswapV2Factory, uniswap_v3::UniswapV3Factory};
use super::{
    amm::{AutomatedMarketMaker, AMM},
    balancer::BalancerFactory,
    error::AMMError,
};
use crate::amms::algebra::AlgebraFactory;
use crate::amms::amm::{AMMType, FlashType, SwapType};
use crate::amms::cleo_v2::CleoV2Factory;
use crate::amms::moe_v2_2::MoeV22Factory;
use crate::amms::uniswap_v4::UniswapV4Factory;
use crate::amms::velo_v2::VeloV2Factory;
use alloy::{
    eips::BlockId,
    network::Network,
    primitives::{Address, B256, U256},
    providers::Provider,
    rpc::types::eth::Log,
};
use eyre::Result;
use indicatif::ProgressBar;
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    hash::{Hash, Hasher},
};

pub trait DiscoverySync {
    fn discover<N, P>(
        &self,
        to_block: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone;

    fn sync<N, P>(
        &self,
        amms: Vec<AMM>,
        to_block: BlockId,
        provider: P,
        pb: Option<&ProgressBar>,
    ) -> impl Future<Output = Result<Vec<AMM>, AMMError>>
    where
        N: Network,
        P: Provider<N> + Clone;
}

pub trait AutomatedMarketMakerFactory: DiscoverySync {
    type PoolVariant: AutomatedMarketMaker + Default;

    /// Address of the factory contract
    fn address(&self) -> Address;

    /// Creates an unsynced pool from a creation log.
    fn create_pool(&self, log: Log) -> Result<AMM, AMMError>;

    /// Returns the block number at which the factory was created.
    fn creation_block(&self) -> u64;

    /// Event signature that indicates when a new pool was created
    fn pool_creation_event(&self) -> B256;

    /// Event signatures signifying when a pool created by the factory should be synced
    fn pool_events(&self) -> Vec<B256> {
        Self::PoolVariant::default().sync_events()
    }

    fn pool_variant(&self) -> Self::PoolVariant {
        Self::PoolVariant::default()
    }
}

macro_rules! factory {
    ($($factory_type:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Serialize, Deserialize)]
        pub enum Factory {
            $($factory_type($factory_type),)+
        }

        impl Factory {
             pub fn address(&self) -> Address {
                match self {
                    $(Factory::$factory_type(factory) => factory.address(),)+
                }
            }

             pub fn discovery_event(&self) -> B256 {
                match self {
                    $(Factory::$factory_type(factory) => factory.pool_creation_event(),)+
                }
            }

             pub fn create_pool(&self, log: Log) -> Result<AMM, AMMError> {
                match self {
                    $(Factory::$factory_type(factory) => factory.create_pool(log),)+
                }
            }

             pub fn creation_block(&self) -> u64 {
                match self {
                    $(Factory::$factory_type(factory) => factory.creation_block(),)+
                }
            }

             pub fn pool_events(&self) -> Vec<B256> {
                match self {
                    $(Factory::$factory_type(factory) => factory.pool_events(),)+
                }
            }

            pub fn variant(&self) -> Variant {
                match self {
                    $(Factory::$factory_type(factory) => AMM::from(factory.pool_variant()).variant(),)+
                }
            }

            pub fn amm_type(&self) -> AMMType {
                match self {
                    $(Factory::$factory_type(factory) => factory.amm_type,)+
                }
            }
        }

        impl Hash for Factory {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.address().hash(state);
            }
        }

        impl PartialEq for Factory {
            fn eq(&self, other: &Self) -> bool {
                self.address() == other.address()
            }
        }

        impl Eq for Factory {}


        impl Factory {
            pub async fn discover<N, P>(&self, to_block: BlockId, provider: P, pb: Option<&ProgressBar>) -> Result<Vec<AMM>, AMMError>
            where
                                N: Network,
                P: Provider<N> + Clone,
            {
                match self {
                    $(Factory::$factory_type(factory) => factory.discover(to_block, provider, pb).await,)+
                }
            }

            pub async fn sync< N, P>(&self, amms: Vec<AMM>, to_block: BlockId, provider: P, pb: Option<&ProgressBar>) -> Result<Vec<AMM>, AMMError>
            where
                                N: Network,
                P: Provider<N> + Clone,
            {
                match self {
                    $(Factory::$factory_type(factory) => factory.sync(amms, to_block, provider, pb).await,)+
                }
            }
        }

        $(
            impl From<$factory_type> for Factory {
                fn from(factory: $factory_type) -> Self {
                    Factory::$factory_type(factory)
                }
            }
        )+
    };
}

factory!(
    UniswapV2Factory,
    UniswapV3Factory,
    BalancerFactory,
    CleoV2Factory,
    MoeV22Factory,
    AlgebraFactory,
    UniswapV4Factory,
    VeloV2Factory
);

#[derive(Default)]
pub struct NoopAMM;
impl AutomatedMarketMaker for NoopAMM {
    fn address(&self) -> Address {
        unreachable!()
    }

    fn sync_events(&self) -> Vec<B256> {
        unreachable!()
    }

    fn sync(&mut self, _log: &Log) -> Result<(), AMMError> {
        unreachable!()
    }

    fn simulate_swap(
        &self,
        _base_token: Address,
        _quote_token: Address,
        _amount_in: U256,
    ) -> Result<U256, AMMError> {
        unreachable!()
    }

    fn simulate_swap_mut(
        &mut self,
        _base_token: Address,
        _quote_token: Address,
        _amount_in: U256,
    ) -> Result<U256, AMMError> {
        unreachable!()
    }
    fn calculate_price(
        &self,
        _base_token: Address,
        _quote_token: Address,
    ) -> Result<f64, AMMError> {
        unreachable!()
    }

    fn tokens(&self) -> Vec<Address> {
        unreachable!()
    }

    async fn init<N, P>(self, _block_number: BlockId, _provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        unreachable!()
    }

    fn token0(&self) -> super::Token {
        todo!()
    }

    fn token1(&self) -> super::Token {
        todo!()
    }

    fn amm_type(&self) -> super::amm::AMMType {
        todo!()
    }

    fn swap_type(&self) -> SwapType {
        todo!()
    }

    fn flash_type(&self) -> FlashType {
        todo!()
    }
}
