//! The node the wallet talks to: a neb-node on this computer or, when there is none, the public node of the project.
//! A node that serves `getutxos` gives the outputs of the wallet in one call per lock; an older node is read block by
//! block. The public node is only trusted for what it shows: the key and the signature stay on this computer, and the
//! network refuses a payment built from a wrong answer.

use std::time::Duration;

use neb_chain::OutPoint;
use neb_chain::tx::LOCK_KEYED;
use neb_json::Value;
use neb_wallet::pq::PqKeys;
use neb_wallet::wallet::{OwnedUtxo, Scan};
use neb_wallet::{RpcClient, Wallet};

use crate::backend::{DEFAULT_NODE, hex32};

/// The public node of the main network, behind TLS.
pub const PUBLIC_NODE: &str = "https://rpc.neuralenginebyte.org";
/// The genesis block id of the main network: the public node must be on this chain.
const MAINNET: &str = "da2f5af7bb4c5e2bcc8d558b2f4f01d4c88557a943e6cff9cd035638fe9439ae";

/// One JSON-RPC call. An `https://` address goes through TLS; any other one uses the plain client of the library.
pub fn call(node: &str, method: &str, params: Vec<Value>) -> Result<Value, String> {
    if !node.starts_with("https://") {
        return RpcClient::new(node)?.call(method, params);
    }
    let request = Value::Object(
        [
            ("jsonrpc".to_string(), Value::String("1.0".into())),
            ("id".to_string(), Value::Number(1)),
            ("method".to_string(), Value::String(method.into())),
            ("params".to_string(), Value::Array(params)),
        ]
        .into(),
    );
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build();
    let sent = agent.post(node).set("Content-Type", "application/json").send_string(&request.to_string());
    // A refused request comes back as a JSON-RPC error with a 4xx or 5xx status: the body is read either way.
    let response = match sent {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(e) => return Err(format!("connect {node}: {e}")),
    };
    let body = response.into_string().map_err(|e| e.to_string())?;
    let value = neb_json::parse(&body).map_err(|e| e.to_string())?;
    if let Some(error) = value.get("error")
        && !error.is_null()
    {
        let message = error.get("message").and_then(Value::as_str).unwrap_or("rpc error");
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        return Err(format!("{message} (code {code})"));
    }
    value.get("result").cloned().ok_or_else(|| "response has no result".to_string())
}

/// The nodes to try, in order: the saved one, then the public node when the saved one is the default.
fn candidates(saved: &str) -> Vec<&str> {
    if saved == DEFAULT_NODE { vec![DEFAULT_NODE, PUBLIC_NODE] } else { vec![saved] }
}

/// The first node that answers, with the height of its best chain. The public node must be on the main network.
pub fn reach(saved: &str) -> Result<(String, u32), String> {
    let mut last = String::new();
    for node in candidates(saved) {
        let height = match call(node, "getblockcount", vec![]) {
            Ok(value) => value.as_u64().and_then(|h| u32::try_from(h).ok()).ok_or("the block count is not a height")?,
            Err(e) => {
                last = e;
                continue;
            }
        };
        if node == PUBLIC_NODE && call(node, "getblockhash", vec![Value::Number(0)])?.as_str() != Some(MAINNET) {
            return Err("the public node is not on the main network".into());
        }
        return Ok((node.to_string(), height));
    }
    Err(last)
}

/// True for a node reached without TLS: a node of the user, read block by block when it must be.
fn local(node: &str) -> bool {
    !node.starts_with("https://")
}

/// The chain id of `node`: the id of its genesis block (spec/node.md section 5.2).
pub fn chain_id(node: &str) -> Result<[u8; 32], String> {
    let genesis = call(node, "getblockhash", vec![Value::Number(0)])?;
    genesis.as_str().and_then(hex32).ok_or_else(|| "bad genesis hash".to_string())
}

/// True for the chain id of the main network.
pub fn is_mainnet(chain_id: &[u8; 32]) -> bool {
    hex32(MAINNET).as_ref() == Some(chain_id)
}

/// The lock of the address of `wallet` that an Ed25519 signature and an ML-DSA-65 signature spend together
/// (spec/pq-locks.md), on the chain `chain_id`. This is the key lock the window shows.
pub fn keyed_lock(wallet: &Wallet, chain_id: &[u8; 32]) -> Option<[u8; 32]> {
    wallet.keys.first().map(|key| PqKeys::of(&key.secret, chain_id).pair_lock)
}

/// The unspent outputs of the wallet keys on the best chain of `node`, whose height is `tip`: those of their
/// Ed25519 locks and those of their two key locks.
pub fn scan(node: &str, tip: u32, wallet: &Wallet) -> Result<Scan, String> {
    let chain_id = chain_id(node)?;
    let hex = |lock: &[u8; 32]| lock.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let mut utxos = Vec::new();
    for key in &wallet.keys {
        let keyed = PqKeys::of(&key.secret, &chain_id);
        let locks = [
            (key.lock_hex(), false),
            (key.multisig_lock_hex(), false),
            (hex(&keyed.pair_lock), true),
            (hex(&keyed.slh_dsa_lock), true),
        ];
        for (lock, keyed) in locks {
            match call(node, "getutxos", vec![Value::String(lock.clone())]) {
                Ok(list) => utxos.extend(owned(&list, &lock, wallet, keyed)?),
                // A node older than `getutxos`, or a lock with more outputs than one call gives: on this computer
                // the library reads the chain block by block.
                Err(e) if (e.contains("method not found") || e.contains("too many outputs")) && local(node) => {
                    return neb_wallet::scan(&RpcClient::new(node)?, wallet).map_err(|e| e.to_string());
                }
                Err(e) => return Err(e),
            }
        }
    }
    utxos.sort_by_key(|u| u.outpoint);
    Ok(Scan { utxos, tip_height: tip })
}

/// Reads the answer of `getutxos` for `lock`. An output that no key of the wallet can spend is left out: anybody can
/// create an output with the lock data of somebody else under another lock type. `keyed` tells that `lock` is a
/// key lock of the wallet, which holds outputs of that type only.
fn owned(list: &Value, lock: &str, wallet: &Wallet, keyed: bool) -> Result<Vec<OwnedUtxo>, String> {
    let bad = || "the node gave an output that cannot be read".to_string();
    let lock_data = hex32(lock).ok_or_else(bad)?;
    let mut utxos = Vec::new();
    for output in list.as_array().ok_or_else(bad)? {
        let int = |name: &str| output.get(name).and_then(Value::as_u64).ok_or_else(bad);
        let lock_type = u8::try_from(int("locktype")?).map_err(|_| bad())?;
        let ours = if keyed { lock_type == LOCK_KEYED } else { wallet.key_for_output(lock_type, &lock_data).is_some() };
        if !ours {
            continue;
        }
        let txid = output.get("txid").and_then(Value::as_str).and_then(hex32).ok_or_else(bad)?;
        utxos.push(OwnedUtxo {
            outpoint: OutPoint { txid, index: u32::try_from(int("index")?).map_err(|_| bad())? },
            amount: int("amount")?,
            lock_type,
            lock_data,
            height: u32::try_from(int("height")?).map_err(|_| bad())?,
            coinbase: output.get("coinbase").and_then(Value::as_bool).ok_or_else(bad)?,
        });
    }
    Ok(utxos)
}

#[cfg(test)]
mod tests {
    use neb_wallet::WalletKey;

    use super::*;

    fn wallet() -> Wallet {
        let mut wallet = Wallet::empty("unused");
        wallet.keys.push(WalletKey::from_secret([7; 32]));
        wallet
    }

    #[test]
    fn the_public_node_is_tried_only_after_the_default_one() {
        assert_eq!(candidates(DEFAULT_NODE), vec![DEFAULT_NODE, PUBLIC_NODE]);
        assert_eq!(candidates("http://10.0.0.5:8432"), vec!["http://10.0.0.5:8432"]);
    }

    #[test]
    fn owned_keeps_the_outputs_a_key_can_spend() {
        let wallet = wallet();
        let lock = wallet.keys[0].lock_hex();
        let txid = "ab".repeat(32);
        // The second output has the lock data of the key under the multisig lock type: the key cannot spend it.
        let answer = format!(
            r#"[{{"txid":"{txid}","index":1,"amount":2000000000,"locktype":1,"height":7,"coinbase":true}},
                {{"txid":"{txid}","index":2,"amount":5,"locktype":2,"height":8,"coinbase":false}}]"#
        );
        let utxos = owned(&neb_json::parse(&answer).unwrap(), &lock, &wallet, false).unwrap();
        assert_eq!(utxos.len(), 1);
        let first = &utxos[0];
        assert_eq!((first.outpoint.index, first.amount, first.height, first.coinbase), (1, 2_000_000_000, 7, true));
        assert_eq!(first.outpoint.txid, [0xab; 32]);
        assert!(wallet.keys[0].controls(first.lock_type, &first.lock_data));
    }

    // Needs the Internet: `cargo test -- --ignored`. The public node answers over TLS, is on the main network and
    // gives the outputs of a lock: none for a new key.
    #[test]
    #[ignore]
    fn the_public_node_answers_over_tls() {
        let tip = call(PUBLIC_NODE, "getblockcount", vec![]).unwrap().as_u64().unwrap() as u32;
        assert_eq!(call(PUBLIC_NODE, "getblockhash", vec![Value::Number(0)]).unwrap().as_str(), Some(MAINNET));
        let mut wallet = Wallet::empty("unused");
        wallet.keys.push(WalletKey::generate());
        let scan = scan(PUBLIC_NODE, tip, &wallet).unwrap();
        assert_eq!((scan.utxos.len(), scan.tip_height), (0, tip));
    }

    // Needs a node on this computer: `cargo test -- --ignored`. A new key holds nothing, on the height of the node.
    #[test]
    #[ignore]
    fn a_new_key_holds_nothing_on_the_local_node() {
        let (node, tip) = reach(DEFAULT_NODE).unwrap();
        assert_eq!(node, DEFAULT_NODE);
        let mut wallet = Wallet::empty("unused");
        wallet.keys.push(WalletKey::generate());
        let scan = scan(&node, tip, &wallet).unwrap();
        assert_eq!((scan.utxos.len(), scan.tip_height), (0, tip));
    }

    #[test]
    fn owned_refuses_an_answer_it_cannot_read() {
        let wallet = wallet();
        let lock = wallet.keys[0].lock_hex();
        let unreadable = [
            r#"{}"#,
            r#"[{"txid":"zz","index":0,"amount":1,"locktype":1,"height":0,"coinbase":true}]"#,
            r#"[{"index":0}]"#,
        ];
        for answer in unreadable {
            assert!(owned(&neb_json::parse(answer).unwrap(), &lock, &wallet, false).is_err(), "{answer}");
        }
    }
}
