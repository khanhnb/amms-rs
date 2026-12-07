//SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract GetTokenDecimalsBatchRequest {
    struct Info {
        uint8 decimals;
        string symbol;
        bool ok;
    }

    constructor(address[] memory tokens) {
        Info[] memory info = new Info[](tokens.length);

        for (uint256 i = 0; i < tokens.length; ++i) {
            address token = tokens[i];

            if (codeSizeIsZero(token)) continue;

            (bool tokenDecimalsSuccess, bytes memory tokenDecimalsData) =
                token.call{gas: 20000}(abi.encodeWithSignature("decimals()"));
            (bool tokenSymbolSuccess, bytes memory tokenSymbolData) =
                token.call{gas: 20000}(abi.encodeWithSignature("symbol()"));

            if (tokenDecimalsSuccess && tokenSymbolSuccess) {
                uint256 tokenDecimals;
                if (tokenDecimalsData.length == 32) {
                    (tokenDecimals) = abi.decode(tokenDecimalsData, (uint256));

                    if (tokenDecimals > 255) {
                        continue;
                    } else {
                        info[i].symbol = abi.decode(tokenSymbolData, (string));
                        info[i].decimals = uint8(tokenDecimals);
                        info[i].ok = true;
                    }
                } else {
                    continue;
                }
            } else {
                continue;
            }
        }

        bytes memory _abiEncodedData = abi.encode(info);
        assembly {
            // Return from the start of the data (discarding the original data address)
            // up to the end of the memory used
            let dataStart := add(_abiEncodedData, 0x20)
            return(dataStart, sub(msize(), dataStart))
        }
    }
}

function codeSizeIsZero(address target) view returns (bool) {
    if (target.code.length == 0) {
        return true;
    } else {
        return false;
    }
}
