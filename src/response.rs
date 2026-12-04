// SPDX-License-Identifier: MIT OR Apache-2.0

//! Types representing structured responses returned by the Electrum server.
//!
//! This module defines deserializable Rust types that correspond to the return values of various
//! Electrum JSON-RPC methods. These types are used to decode responses for specific request types
//! defined in the [`crate::request`] module.

use std::collections::HashMap;

use bitcoin::{
    absolute,
    hashes::{Hash, HashEngine},
    Amount, BlockHash, SignedAmount,
};

use crate::DoubleSHA;

/// Response to the `"server.version"` method.
///
/// Returns the server's software version and the negotiated protocol version.
///
/// See: <https://electrum-protocol.readthedocs.io/en/latest/protocol-methods.html#server-version>
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(from = "(String, String)")]
pub struct ServerVersionResp {
    /// Server software version (e.g. `"ElectrumX 1.18.0"`).
    pub server_software: String,

    /// Negotiated protocol version (e.g. `"1.4"`).
    pub protocol_version: String,
}

impl From<(String, String)> for ServerVersionResp {
    fn from((server_software, protocol_version): (String, String)) -> Self {
        Self {
            server_software,
            protocol_version,
        }
    }
}

/// Response to the `"blockchain.block.header"` method (without checkpoint).
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct HeaderResp {
    /// The block header at the requested height.
    #[serde(deserialize_with = "crate::custom_serde::from_consensus_hex")]
    pub header: bitcoin::block::Header,
}

/// Response to the `"blockchain.block.header"` method with a `cp_height` parameter.
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct HeaderWithProofResp {
    /// A Merkle branch connecting the header to the provided checkpoint root.
    pub branch: Vec<DoubleSHA>,

    /// The block header at the requested height.
    #[serde(deserialize_with = "crate::custom_serde::from_consensus_hex")]
    pub header: bitcoin::block::Header,

    /// The Merkle root for the header chain up to the checkpoint height.
    pub root: DoubleSHA,
}

/// Response to the `"blockchain.block.headers"` method (without checkpoint).
///
/// Supports both the pre-1.6 format (concatenated hex in `"hex"` field) and the v1.6 format
/// (array of hex strings in `"headers"` field).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct HeadersResp {
    /// The number of headers returned.
    pub count: usize,

    /// The deserialized headers returned by the server.
    #[serde(
        alias = "hex",
        alias = "headers",
        deserialize_with = "crate::custom_serde::headers_from_hex_or_list"
    )]
    pub headers: Vec<bitcoin::block::Header>,

    /// The server's maximum allowed headers per request.
    pub max: usize,
}

/// Response to the `"blockchain.block.headers"` method with a `cp_height` parameter.
///
/// Supports both the pre-1.6 format (concatenated hex in `"hex"` field) and the v1.6 format
/// (array of hex strings in `"headers"` field).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct HeadersWithCheckpointResp {
    /// The number of headers returned.
    pub count: usize,

    /// The deserialized headers returned by the server.
    #[serde(
        alias = "hex",
        alias = "headers",
        deserialize_with = "crate::custom_serde::headers_from_hex_or_list"
    )]
    pub headers: Vec<bitcoin::block::Header>,

    /// The server's maximum allowed headers per request.
    pub max: usize,

    /// The Merkle root of all headers up to the checkpoint height.
    pub root: DoubleSHA,

    /// A Merkle branch proving inclusion of the last header in the checkpoint root.
    pub branch: Vec<DoubleSHA>,
}

/// Response to the `"blockchain.estimatefee"` method.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(transparent)]
pub struct EstimateFeeResp {
    /// The estimated fee rate, or `None` if the server could not estimate.
    #[serde(deserialize_with = "crate::custom_serde::feerate_opt_from_btc_per_kb")]
    pub fee_rate: Option<bitcoin::FeeRate>,
}

/// Response to the `"blockchain.headers.subscribe"` method.
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct HeadersSubscribeResp {
    /// The latest block header known to the server.
    #[serde(
        rename = "hex",
        deserialize_with = "crate::custom_serde::from_consensus_hex"
    )]
    pub header: bitcoin::block::Header,

    /// The height of the block in the header.
    pub height: u32,
}

/// Response to the `"blockchain.relayfee"` method.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(transparent)]
pub struct RelayFeeResp {
    /// The minimum fee amount that the server will accept for relaying transactions.
    #[serde(with = "bitcoin::amount::serde::as_btc")]
    pub fee: Amount,
}

/// Response to the `"blockchain.scripthash.get_balance"` method.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct GetBalanceResp {
    /// The confirmed balance in satoshis.
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub confirmed: Amount,

    /// The unconfirmed balance in satoshis.
    ///
    /// Can be negative when confirmed outputs are spent in the mempool.
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub unconfirmed: SignedAmount,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
pub enum Tx {
    Mempool(MempoolTx),
    Confirmed(ConfirmedTx),
}

impl Tx {
    pub fn txid(&self) -> bitcoin::Txid {
        match self {
            Tx::Mempool(MempoolTx { txid, .. }) => *txid,
            Tx::Confirmed(ConfirmedTx { txid, .. }) => *txid,
        }
    }

    pub fn confirmation_height(&self) -> Option<absolute::Height> {
        match self {
            Tx::Mempool(_) => None,
            Tx::Confirmed(ConfirmedTx { height, .. }) => Some(*height),
        }
    }

    /// Returns the transaction height as represented by the Electrum API.
    ///
    /// * Confirmed transactions have a height > 0.
    /// * Unconfirmed transactions either have a height of 0 or -1.
    ///   * 0 means transaction inputs are all confirmed.
    ///   * -1 means not all transaction inputs are confirmed.
    pub fn electrum_height(&self) -> i64 {
        match self {
            Tx::Mempool(mempool_tx) if mempool_tx.confirmed_inputs => 0,
            Tx::Mempool(_) => -1,
            Tx::Confirmed(confirmed_tx) => confirmed_tx.height.to_consensus_u32() as i64,
        }
    }
}

/// A confirmed transaction entry returned by `"blockchain.scripthash.get_history"`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ConfirmedTx {
    /// The transaction ID.
    #[serde(rename = "tx_hash")]
    pub txid: bitcoin::Txid,

    /// The height of the block containing this transaction.
    pub height: absolute::Height,
}

/// An unconfirmed transaction returned by `"blockchain.scripthash.get_mempool"`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct MempoolTx {
    /// The transaction ID.
    #[serde(rename = "tx_hash")]
    pub txid: bitcoin::Txid,

    /// The fee paid by the transaction in satoshis.
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub fee: bitcoin::Amount,

    /// Whether all inputs are confirmed.
    #[serde(
        rename = "height",
        deserialize_with = "crate::custom_serde::all_inputs_confirmed_bool_from_height"
    )]
    pub confirmed_inputs: bool,
}

/// Response entry from the `"blockchain.scripthash.listunspent"` method.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Utxo {
    /// The height of the block in which the UTXO was confirmed, or `0` if unconfirmed.
    pub height: absolute::Height,

    /// The output index of the transaction.
    pub tx_pos: usize,

    /// The transaction ID that created this UTXO.
    #[serde(rename = "tx_hash")]
    pub txid: bitcoin::Txid,

    /// The value of the UTXO in satoshis.
    #[serde(with = "bitcoin::amount::serde::as_sat")]
    pub value: bitcoin::Amount,
}

/// Response to the `"blockchain.transaction.get"` method.
///
/// Contains the full deserialized transaction.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(transparent)]
pub struct FullTx {
    /// The full transaction.
    #[serde(deserialize_with = "crate::custom_serde::from_consensus_hex")]
    pub tx: bitcoin::Transaction,
}

/// Response to the `"blockchain.transaction.get_merkle"` method.
///
/// Contains a Merkle proof of inclusion in a block.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct TxMerkle {
    /// The height of the block containing the transaction.
    pub block_height: absolute::Height,

    /// The Merkle branch connecting the transaction to the block root.
    pub merkle: Vec<DoubleSHA>,

    /// The transaction's position in the block's Merkle tree.
    pub pos: usize,
}

impl TxMerkle {
    /// Returns the merkle root of a [`Header`] which satisfies this proof.
    ///
    /// [`Header`]: bitcoin::block::Header
    pub fn expected_merkle_root(&self, txid: bitcoin::Txid) -> bitcoin::TxMerkleNode {
        let mut index = self.pos;
        let mut cur = txid.to_raw_hash();
        for next_hash in &self.merkle {
            cur = DoubleSHA::from_engine({
                let mut engine = DoubleSHA::engine();
                if index % 2 == 0 {
                    engine.input(cur.as_ref());
                    engine.input(next_hash.as_ref());
                } else {
                    engine.input(next_hash.as_ref());
                    engine.input(cur.as_ref());
                };
                engine
            });
            index /= 2;
        }
        cur.into()
    }
}

/// Response to the `"blockchain.transaction.id_from_pos"` method.
///
/// Returns the transaction ID at the given position in a block.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(transparent)]
pub struct TxidFromPos {
    /// The transaction ID located at the specified position.
    pub txid: bitcoin::Txid,
}

/// Response entry from the `"mempool.get_fee_histogram"` method.
///
/// Describes one fee-rate bin and the total weight of transactions at or above that rate.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct FeePair {
    /// The minimum fee rate (in sat/vB) for this bucket.
    #[serde(deserialize_with = "crate::custom_serde::feerate_from_sat_per_byte")]
    pub fee_rate: bitcoin::FeeRate,

    /// The total weight (in vbytes) of transactions at or above this fee rate.
    #[serde(deserialize_with = "crate::custom_serde::weight_from_vb")]
    pub weight: bitcoin::Weight,
}

/// Response to the `"blockchain.transaction.broadcast_package"` method (non-verbose mode).
///
/// See: <https://electrum-protocol.readthedocs.io/en/latest/protocol-methods.html#blockchain-transaction-broadcast-package>
#[derive(Debug, Clone, serde::Deserialize)]
pub struct BroadcastPackageResp {
    /// Whether the package was accepted by the server.
    pub success: bool,

    /// Per-transaction errors for txs that were not accepted, if any.
    ///
    /// Present when `success` is `false`.
    pub errors: Option<Vec<BroadcastPackageError>>,
}

/// A per-transaction rejection inside [`BroadcastPackageResp::errors`].
#[derive(Debug, Clone, serde::Deserialize)]
pub struct BroadcastPackageError {
    /// The rejected transaction's txid.
    pub txid: bitcoin::Txid,

    /// The rejection reason (e.g. `"bad-txns-inputs-missingorspent"`).
    pub error: String,
}

/// Response to the `"mempool.get_info"` method.
///
/// Provides fee-related information about the server's mempool.
///
/// See: <https://electrum-protocol.readthedocs.io/en/latest/protocol-methods.html#mempool-get-info>
#[derive(Debug, Clone, serde::Deserialize)]
pub struct MempoolInfoResp {
    /// The minimum fee rate for a transaction to be accepted into the mempool.
    #[serde(deserialize_with = "crate::custom_serde::feerate_from_btc_per_kb")]
    pub mempoolminfee: bitcoin::FeeRate,

    /// The minimum relay fee rate.
    #[serde(deserialize_with = "crate::custom_serde::feerate_from_btc_per_kb")]
    pub minrelaytxfee: bitcoin::FeeRate,

    /// The incremental relay fee rate.
    #[serde(deserialize_with = "crate::custom_serde::feerate_from_btc_per_kb")]
    pub incrementalrelayfee: bitcoin::FeeRate,
}

/// Response to the `"server.features"` method.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ServerFeatures {
    /// Hosts.
    pub hosts: HashMap<String, ServerHostValues>,

    /// The hash of the genesis block.
    ///
    ///  This is used to detect if a peer is connected to one serving a different network.
    pub genesis_hash: BlockHash,

    /// The hash function the server uses for script hashing.
    ///
    /// The default is `"sha-256"`.
    pub hash_function: String,

    /// A string that identifies the server software.
    pub server_version: String,

    /// The max protocol version.
    pub protocol_max: String,

    /// The min protocol version.
    pub protocol_min: String,

    /// The pruning limit.
    pub pruning: Option<u32>,

    /// Silent Payments protocol versions supported by the server.
    pub silent_payments: Option<Vec<u32>>,
}

/// Server host values.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ServerHostValues {
    /// SSL Port.
    pub ssl_port: Option<u16>,
    /// TCP Port.
    pub tcp_port: Option<u16>,
}

/// Response entry from the `"blockchain.silentpayments.subscribe"` method.
#[cfg(feature = "frigate")]
#[derive(Debug, Clone, serde::Deserialize, PartialEq, Eq)]
pub struct SpSubscribeResp {
    /// The silent payment address that has been subscribed.
    pub address: String,

    /// An array of the labels that are subscribed to (must include 0).
    pub labels: Vec<u32>,

    /// The block height from which the subscription scan was started.
    pub start_height: u32,
}

/// A transaction returned by `"blockchain.silentpayments.subscribe"` notification.
#[cfg(feature = "frigate")]
#[derive(Debug, Clone, serde::Deserialize)]
pub struct TxTweak {
    /// The block height at which the transaction was confirmed, or `0` for a mempool transaction.
    pub height: u32,

    /// The transaction hash in hexadecimal.
    pub tx_hash: bitcoin::Txid,

    /// The tweak key (input_hash*A) for the transaction in compressed format.
    pub tweak_key: bitcoin::secp256k1::PublicKey,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_balance_preserves_negative_unconfirmed() {
        let response: GetBalanceResp =
            serde_json::from_str(r#"{"confirmed":0,"unconfirmed":-100}"#).unwrap();

        assert_eq!(response.unconfirmed, SignedAmount::from_sat(-100));
    }

    #[cfg(feature = "frigate")]
    #[test]
    fn deserializes_silent_payment_subscription_response() {
        let response: SpSubscribeResp = serde_json::from_value(serde_json::json!({
            "address": "tsp1test",
            "labels": [0, 1],
            "start_height": 840_000
        }))
        .unwrap();

        assert_eq!(
            response,
            SpSubscribeResp {
                address: "tsp1test".into(),
                labels: vec![0, 1],
                start_height: 840_000,
            }
        );
    }
}
