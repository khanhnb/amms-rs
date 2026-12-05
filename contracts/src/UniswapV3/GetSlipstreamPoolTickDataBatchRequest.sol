//SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

import "./interfaces/IUniswapV3.sol";

/**
 * @dev This contract is not meant to be deployed. Instead, use a static call with the
 *       deployment bytecode as payload.
 *
 *      Same input and output as GetUniswapV3PoolTickDataBatchRequest, but only for
 *      Velodrome / Aerodrome Slipstream pools, whose ticks(int24) returns 10 words:
 *        0 liquidityGross (uint128)
 *        1 liquidityNet (int128)
 *        2 stakedLiquidityNet (int128)                  -> ignored
 *        3 feeGrowthOutside0X128 (uint256)
 *        4 feeGrowthOutside1X128 (uint256)
 *        5 rewardGrowthOutsideX128 (uint256)            -> ignored
 *        6 tickCumulativeOutside (int56)
 *        7 secondsPerLiquidityOutsideX128 (uint160)
 *        8 secondsOutside (uint32)
 *        9 initialized (bool)
 *      GetUniswapV3PoolTickDataBatchRequest decodes 10 words as the Ramses BoostedInfo layout
 *      (Mantle), so it must stay unchanged and cannot be used for Slipstream.
 */
contract GetSlipstreamPoolTickDataBatchRequest {
    struct TickDataInfo {
        address pool;
        int24[] ticks;
    }

    uint256 internal constant SLIPSTREAM_TICK_INFO_SIZE = 10 * 32;

    constructor(TickDataInfo[] memory allPoolInfo) {
        IUniswapV3Pool.Info[][] memory tickInfoReturn =
            new IUniswapV3Pool.Info[][](allPoolInfo.length);

        for (uint256 i = 0; i < allPoolInfo.length; ++i) {
            IUniswapV3Pool.Info[] memory tickInfo =
                new IUniswapV3Pool.Info[](allPoolInfo[i].ticks.length);

            for (uint256 j = 0; j < allPoolInfo[i].ticks.length; ++j) {
                tickInfo[j] =
                    getTickInfo(allPoolInfo[i].pool, allPoolInfo[i].ticks[j]);
            }

            tickInfoReturn[i] = tickInfo;
        }

        // ensure abi encoding, not needed here but increase reusability for different return types
        // note: abi.encode add a first 32 bytes word with the address of the original data
        bytes memory abiEncodedData = abi.encode(tickInfoReturn);

        assembly {
            // Return from the start of the data (discarding the original data address)
            // up to the end of the memory used
            let dataStart := add(abiEncodedData, 0x20)
            return(dataStart, sub(msize(), dataStart))
        }
    }

    /// @dev Calls ticks(int24) and maps the Slipstream layout to the standard UniswapV3 Info.
    ///      Words are read raw and narrowed with explicit casts (truncate, never revert).
    function getTickInfo(address pool, int24 tick)
        internal
        view
        returns (IUniswapV3Pool.Info memory info)
    {
        (bool success, bytes memory returnData) = pool.staticcall(
            abi.encodeWithSelector(IUniswapV3Pool.ticks.selector, tick)
        );
        if (!success) revert("ticks(int24) failed");
        if (returnData.length != SLIPSTREAM_TICK_INFO_SIZE) {
            revert("unsupported Slipstream ticks(int24) return data");
        }

        uint256 w0;
        uint256 w1;
        uint256 w3;
        uint256 w4;
        uint256 w6;
        uint256 w7;
        uint256 w8;
        uint256 w9;
        assembly {
            let p := add(returnData, 0x20)
            w0 := mload(p)
            w1 := mload(add(p, 0x20))
            w3 := mload(add(p, 0x60))
            w4 := mload(add(p, 0x80))
            w6 := mload(add(p, 0xc0))
            w7 := mload(add(p, 0xe0))
            w8 := mload(add(p, 0x100))
            w9 := mload(add(p, 0x120))
        }

        info.liquidityGross = uint128(w0);
        info.liquidityNet = int128(int256(w1));
        info.feeGrowthOutside0X128 = w3;
        info.feeGrowthOutside1X128 = w4;
        info.tickCumulativeOutside = int56(int256(w6));
        info.secondsPerLiquidityOutsideX128 = uint160(w7);
        info.secondsOutside = uint32(w8);
        info.initialized = w9 != 0;
    }
}
