use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
};

use alloy::{
    eips::BlockId, network::Network, primitives::Address, providers::Provider, sol,
    sol_types::SolValue,
};
use error::{AMMError, BatchContractError};
use futures::{stream::FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};

pub mod algebra;
pub mod amm;
pub mod balancer;
pub mod cleo_v2;
pub mod consts;
pub mod erc_4626;
pub mod error;
pub mod factory;
pub mod float;
pub mod moe_v2_2;
pub mod uniswap_v2;
pub mod uniswap_v3;
pub mod uniswap_v4;
pub mod velo_v2;

sol! {
    #[sol(rpc)]
    GetTokenDecimalsBatchRequest,
    "src/amms/abi/GetTokenDecimalsBatchRequest.json",
}

sol!(
#[derive(Debug, PartialEq, Eq)]
#[sol(rpc)]
contract IERC20 {
    function decimals() external view returns (uint8);
    function symbol() external view returns (string memory);
});

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Token {
    pub address: Address,
    #[serde(default)]
    pub decimals: u8,
    #[serde(default)]
    pub symbol: String,
    // TODO: add optional tax
}

impl Token {
    pub async fn new<N, P>(address: Address, provider: P) -> Result<Self, AMMError>
    where
        N: Network,
        P: Provider<N> + Clone,
    {
        let ierc20 = IERC20::new(address, provider);
        let decimals = ierc20.decimals().call().await?;
        let symbol = ierc20.symbol().call().await?;

        Ok(Self {
            address,
            decimals,
            symbol,
        })
    }

    // Used by v2-like amms
    pub const fn new_with_decimals_and_symbol(
        address: Address,
        decimals: u8,
        symbol: String,
    ) -> Self {
        Self {
            address,
            decimals,
            symbol,
        }
    }

    pub const fn address(&self) -> &Address {
        &self.address
    }

    pub const fn decimals(&self) -> u8 {
        self.decimals
    }
}

impl From<Address> for Token {
    fn from(address: Address) -> Self {
        Self {
            address,
            decimals: 0,
            symbol: String::new(),
        }
    }
}

impl Hash for Token {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.address.hash(state);
    }
}

/// Fetches the decimal precision for a list of ERC-20 tokens.
///
/// # Returns
/// A map of token addresses to their decimal precision.
/// Used by v3-like amms.
pub async fn get_token_decimals<N, P>(
    tokens: Vec<Address>,
    provider: P,
) -> Result<HashMap<Address, (u8, String)>, BatchContractError>
where
    N: Network,
    P: Provider<N> + Clone + Clone,
{
    // the batch contract returns its data as created code, capped at 24,576 bytes (EIP-170):
    // ~192 bytes per token with a short symbol, so 128 tokens (24,640 bytes) overflow
    let step = 64;

    let mut futures = FuturesUnordered::new();
    tokens.chunks(step).for_each(|group| {
        let provider = provider.clone();
        let deployer =
            GetTokenDecimalsBatchRequest::deploy_builder(provider.clone(), group.to_vec());
        futures.push(async move {
            let res = deployer.call_raw().block(BlockId::latest()).await?;
            let return_data = <Vec<(u32, String, bool)> as SolValue>::abi_decode(&res)?;
            Ok::<(Vec<Address>, Vec<(u32, String, bool)>), BatchContractError>((
                group.to_vec(),
                return_data,
            ))
        });
    });

    let mut token_decimals = HashMap::new();
    while let Some(res) = futures.next().await {
        let (group, return_data) = res?;
        for (pool_data, pool_address) in return_data.iter().zip(group.iter()) {
            if pool_data.2 {
                token_decimals.insert(*pool_address, (pool_data.0 as u8, pool_data.1.clone()));
            }
        }
    }
    Ok(token_decimals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::{primitives::address, providers::ProviderBuilder};

    #[test]
    #[ignore = "requires World Chain RPC"]
    fn get_token_decimals_accepts_zero_decimal_tokens() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let rpc = std::env::var("WORLD_RPC")
                .unwrap_or_else(|_| "https://worldchain-mainnet.g.alchemy.com/public".to_string());
            let provider = ProviderBuilder::new().connect_http(rpc.parse().unwrap());

            let clpc = address!("0x4bdc50829003cc017443bf9bfb3ac82f3f0c4ad4");
            let usdc = address!("0x79a02482a880bce3f13e09da970dc34db4cd24d1");
            let weth = address!("0x4200000000000000000000000000000000000006");
            let no_code = address!("0x000000000000000000000000000000000000dead");

            let info = get_token_decimals(vec![clpc, usdc, weth, no_code], provider)
                .await
                .unwrap();

            assert_eq!(info.get(&clpc), Some(&(0, "CLPC".to_string())));
            assert_eq!(info.get(&usdc), Some(&(6, "USDC".to_string())));
            assert_eq!(info.get(&weth), Some(&(18, "WETH".to_string())));
            assert_eq!(info.get(&no_code), None);
        });
    }

    /// The batch contract returns its data as the created contract's code, capped at 24,576
    /// bytes (EIP-170, `CreateContractSizeLimit`): a full chunk must stay under it.
    #[test]
    #[ignore = "requires World Chain RPC"]
    fn get_token_decimals_full_chunks_fit_code_size_limit() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let rpc = std::env::var("WORLD_RPC")
                .unwrap_or_else(|_| "https://worldchain-mainnet.g.alchemy.com/public".to_string());
            let provider = ProviderBuilder::new().connect_http(rpc.parse().unwrap());

            let clpc = address!("0x4bdc50829003cc017443bf9bfb3ac82f3f0c4ad4");
            let usdc = address!("0x79a02482a880bce3f13e09da970dc34db4cd24d1");
            let weth = address!("0x4200000000000000000000000000000000000006");
            // duplicates are fine: each entry is encoded on its own, so the size is the same
            let tokens: Vec<Address> = [clpc, usdc, weth].into_iter().cycle().take(300).collect();

            let info = get_token_decimals(tokens, provider).await.unwrap();

            assert_eq!(info.get(&clpc), Some(&(0, "CLPC".to_string())));
            assert_eq!(info.get(&usdc), Some(&(6, "USDC".to_string())));
            assert_eq!(info.get(&weth), Some(&(18, "WETH".to_string())));
        });
    }
}
