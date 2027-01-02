//! What the window asks of the wallet library: the key file, the balance and a payment. No drawing here.

use std::path::{Path, PathBuf};

use neb_chain::Transaction;
use neb_chain::auth::Lock;
use neb_chain::tx::LOCK_SINGLE;
use neb_json::Value;
use neb_wallet::pq::{self, Signer};
use neb_wallet::wallet::{OwnedUtxo, change_lock};
use neb_wallet::{
    ADDRESS_PREFIX, FEE, SelectError, Wallet, WalletError, WalletKey, decode_recipient, encode_keyed_address,
    format_amount, parse_amount, pay_with,
};

use crate::{remote, upgrade};

pub const DEFAULT_NODE: &str = "http://127.0.0.1:8432";

/// The folder of the key file and the settings: `NEB_WALLET_DIR` when set, else the data folder of the user.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("NEB_WALLET_DIR") {
        return PathBuf::from(dir);
    }
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let base = if cfg!(windows) {
        var("APPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Application Support"))
    } else {
        var("XDG_DATA_HOME").or_else(|| var("HOME").map(|h| h.join(".local/share")))
    };
    base.unwrap_or_else(|| PathBuf::from(".")).join("neb-wallet")
}

/// The path of the key file as the window shows it: the folder of the user is written `~`, so that a picture of the
/// window does not carry the name of the account.
pub fn shown_wallet_path() -> String {
    let path = wallet_path();
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    match home.and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) => Path::new("~").join(rest).display().to_string(),
        None => path.display().to_string(),
    }
}

pub fn wallet_path() -> PathBuf {
    data_dir().join("wallet.txt")
}

fn settings_path() -> PathBuf {
    data_dir().join("node.txt")
}

/// The JSON-RPC address of the node, as saved by the user.
pub fn load_node() -> String {
    std::fs::read_to_string(settings_path())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_NODE.to_string())
}

pub fn save_node(url: &str) -> Result<(), String> {
    std::fs::create_dir_all(data_dir()).map_err(|e| e.to_string())?;
    std::fs::write(settings_path(), url.trim()).map_err(|e| e.to_string())
}

/// Creates the key file with one new key, encrypted with `password`.
pub fn create(path: &Path, password: &str) -> Result<Wallet, String> {
    std::fs::create_dir_all(data_dir()).map_err(|e| e.to_string())?;
    Wallet::create_encrypted(path, password).map_err(|e| e.to_string())
}

/// Creates the key file from a 64-hex secret, encrypted with `password`.
pub fn import(path: &Path, secret: &str, password: &str) -> Result<Wallet, String> {
    let key = WalletKey::from_text(secret.trim())?;
    std::fs::create_dir_all(data_dir()).map_err(|e| e.to_string())?;
    let mut wallet = Wallet::empty(path.display().to_string());
    wallet.keys.push(key);
    wallet.encrypt(password).map_err(|e| e.to_string())?;
    Ok(wallet)
}

/// Opens the key file. A wrong password is an error.
pub fn unlock(path: &Path, password: &str) -> Result<Wallet, String> {
    let wallet = Wallet::load_with_password(path, password).map_err(|e| e.to_string())?;
    if wallet.keys.is_empty() {
        return Err("the wallet has no keys".into());
    }
    Ok(wallet)
}

/// Adds a key to the open key file and saves the file. Gives the position of the key, which may already be there.
pub fn add_key(wallet: &mut Wallet, key: WalletKey) -> Result<usize, String> {
    if let Some(index) = wallet.keys.iter().position(|k| k.lock_data == key.lock_data) {
        return Ok(index);
    }
    wallet.keys.push(key);
    if let Err(e) = wallet.save() {
        wallet.keys.pop();
        return Err(e.to_string());
    }
    Ok(wallet.keys.len() - 1)
}

/// One account: a wallet that holds a single key of the key file. It has no file and is never saved.
pub fn account(wallet: &Wallet, index: usize) -> Option<Wallet> {
    let key = wallet.keys.get(index)?;
    let mut view = Wallet::empty(String::new());
    view.keys.push(WalletKey::from_secret(key.secret));
    Some(view)
}

pub fn address(wallet: &Wallet) -> String {
    wallet.keys.first().map(|k| k.address.clone()).unwrap_or_default()
}

/// What the node says of the coins of the wallet, as texts ready to show.
#[derive(Clone, Debug, PartialEq)]
pub struct Balance {
    pub height: u32,
    pub spendable: String,
    /// Coinbase outputs younger than 100 blocks; empty when there are none.
    pub maturing: String,
    /// Coins of an address that is closed until it has its new key, or that waits 100 blocks after the seed height;
    /// empty when there are none.
    pub held: String,
    /// The answer came from the public node: no node answered on this computer.
    pub public: bool,
    /// The address of the account that an ML-DSA-65 signature spends; empty while the chain has no such addresses.
    pub keyed_address: String,
    /// Where the standard address of the account stands in its upgrade to a post-quantum key.
    pub upgrade: upgrade::State,
}

/// Asks the first node that answers: the saved one, then the public node when the saved one is the default.
pub fn balance(wallet: &Wallet, node: &str) -> Result<Balance, String> {
    let (node, tip) = remote::reach(node)?;
    let scan = remote::scan(&node, tip, wallet)?;
    let (mature, all) = (scan.mature_balance(), scan.balance());
    let mut held = 0;
    let mut state = upgrade::State::Blocked(upgrade::NO_ANSWER);
    // A node says in `getinfo` whether the next block takes key locks; an older node does not say it.
    let key_locks = remote::call(&node, "getinfo", vec![])
        .ok()
        .and_then(|info| info.get("keylocks").and_then(Value::as_bool))
        .unwrap_or(false);
    let keyed_address = if key_locks {
        let chain_id = remote::chain_id(&node)?;
        let lock = remote::keyed_lock(wallet, &chain_id).ok_or("the wallet has no keys")?;
        let key = wallet.keys.first().ok_or("the wallet has no keys")?;
        let closed;
        let seed = seed_rule(&node, &chain_id).0;
        (state, closed) = upgrade::state(&node, &chain_id, key, &scan.utxos, scan.tip_height + 1, seed)?;
        if closed || matches!(state, upgrade::State::Sealed { .. }) {
            let of_address = |u: &&OwnedUtxo| (u.lock_type, u.lock_data) == (LOCK_SINGLE, key.lock_data);
            held = scan.mature().iter().filter(of_address).map(|u| u.amount).sum();
        }
        encode_keyed_address(ADDRESS_PREFIX, &lock)
    } else {
        String::new()
    };
    Ok(Balance {
        height: scan.tip_height,
        spendable: format_amount(mature - held),
        maturing: if all > mature { format_amount(all - mature) } else { String::new() },
        held: if held > 0 { format_amount(held) } else { String::new() },
        public: node == remote::PUBLIC_NODE,
        keyed_address,
        upgrade: state,
    })
}

/// The lowest fee of a payment. A payment that spends many coins pays its size in bytes instead, which is more.
pub fn fee() -> String {
    format_amount(FEE)
}

/// Removes what a pasted address may carry and an address never holds: line breaks, spaces, control characters.
/// The Receive screen shows an address on three lines, and a selection of that text copies the line breaks.
pub fn tidy(text: &mut String) {
    text.retain(|c| !c.is_whitespace() && !c.is_control());
}

/// True when `text` is an address of the network.
pub fn is_address(text: &str) -> bool {
    decode_recipient(ADDRESS_PREFIX, text.trim()).is_ok()
}

/// True when `text` is an amount above zero.
pub fn is_amount(text: &str) -> bool {
    parse_amount(text.trim()).is_ok_and(|a| a > 0)
}

/// Signs and submits a payment; returns the transaction id. The steps are those of `neb-wallet send`.
pub fn send(wallet: &Wallet, node: &str, to: &str, amount: &str) -> Result<String, String> {
    let amount = parse_amount(amount.trim()).map_err(|e| e.to_string())?;
    let recipient = decode_recipient(ADDRESS_PREFIX, to.trim()).map_err(|e| e.to_string())?;
    let change = change_lock(wallet).map_err(|e| e.to_string())?;
    let (node, tip) = remote::reach(node)?;
    let scan = remote::scan(&node, tip, wallet)?;
    let chain_id = remote::chain_id(&node)?;
    // The state of a lock at the tip; a node without `getlock` has open locks only. The code is the one of an
    // unknown method, whatever the node or the public endpoint writes next to it.
    let state_of = |lock: &Lock| match remote::call(&node, "getlock", pq::lock_state_params(lock)) {
        Ok(answer) => pq::read_lock_state(&answer),
        Err(e) if e.ends_with("(code -32601)") => Ok(None),
        Err(e) => Err(WalletError::Rpc(e)),
    };
    let (seed, publish) = seed_rule(&node, &chain_id);
    let signer = Signer::with_states(wallet, chain_id, scan.tip_height + 1, &scan.utxos, state_of)
        .map_err(|e| e.to_string())?
        .sealed_from(seed, publish);
    let coins: Vec<OwnedUtxo> = scan.mature().into_iter().filter(|u| signer.spendable(u)).collect();
    let tx = payment(wallet, &coins, recipient, amount, &chain_id, change, Some(&signer))?;
    submit(&node, &tx)
}

/// The seed height of the chain of `node`, and whether a payment may carry the proof of a seed, which publishes an
/// Ed25519 key (spec/pq-locks.md section 6.6). On the main network the wallet library holds the height and takes it
/// from no node. On another chain the node reports it, and only a debug build pays with a proof there.
pub(crate) fn seed_rule(node: &str, chain_id: &[u8; 32]) -> (Option<u32>, bool) {
    let told = remote::call(node, "getinfo", vec![]).ok().and_then(|info| pq::read_seed_from(&info));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    pq::seed_rule(chain_id, told, cfg!(debug_assertions), now)
}

/// Gives `tx` to `node`; returns the transaction id.
pub(crate) fn submit(node: &str, tx: &Transaction) -> Result<String, String> {
    let hex: String = tx.encode().iter().map(|b| format!("{b:02x}")).collect();
    let sent = remote::call(node, "sendrawtransaction", vec![Value::String(hex)])?;
    sent.as_str().map(str::to_string).ok_or_else(|| "transaction id is not a string".to_string())
}

/// The signed transaction of a payment. Its fee is `FEE`, or its size in bytes when the payment spends so many
/// coins that the size is larger: the node refuses less than one base unit per byte.
fn payment(
    wallet: &Wallet,
    coins: &[OwnedUtxo],
    recipient: Lock,
    amount: u64,
    chain_id: &[u8; 32],
    change: [u8; 32],
    signer: Option<&Signer>,
) -> Result<Transaction, String> {
    match pay_with(wallet, coins, &[(recipient, amount)], chain_id, change, signer) {
        Ok((tx, _)) => Ok(tx),
        Err(WalletError::Select(e)) => Err(select_error(&e)),
        Err(e) => Err(e.to_string()),
    }
}

/// Why the coins of the account do not make the payment, in words for the screen and amounts in NEB.
fn select_error(error: &SelectError) -> String {
    match error {
        SelectError::ZeroTarget => "Enter an amount above zero.".into(),
        SelectError::TooManyInputs => "This payment needs more than 255 coins. Send a smaller amount first.".into(),
        SelectError::Insufficient { available, needed } => format!(
            "Not enough spendable NEB on this account: {} available, {} needed with the fee.",
            format_amount(*available),
            format_amount(*needed)
        ),
    }
}

pub(crate) fn hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("neb-wallet-desktop-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a temporary folder");
        dir.join("wallet.txt")
    }

    // 100 coins of 1 NEB make a transaction larger than 10,000 bytes: a fee of `FEE` would be refused by the node.
    #[test]
    fn a_payment_of_many_coins_pays_one_base_unit_per_byte() {
        let mut wallet = Wallet::empty("");
        wallet.keys = vec![WalletKey::from_secret([5u8; 32])];
        let lock = wallet.keys[0].lock_data;
        let coins: Vec<OwnedUtxo> = (0..120)
            .map(|index| OwnedUtxo {
                outpoint: neb_chain::OutPoint { txid: [4u8; 32], index },
                amount: 100_000_000,
                lock_type: neb_chain::tx::LOCK_SINGLE,
                lock_data: lock,
                height: 1,
                coinbase: false,
            })
            .collect();
        let tx = payment(
            &wallet,
            &coins,
            (neb_chain::tx::LOCK_SINGLE, [1u8; 32]),
            100 * 100_000_000,
            &[7u8; 32],
            lock,
            None,
        )
        .expect("a payment");
        let size = tx.encode().len() as u64;
        let spent = tx.inputs.len() as u64 * 100_000_000;
        let fee = spent - tx.outputs.iter().map(|o| o.amount).sum::<u64>();
        assert!(size > FEE, "the test needs a transaction larger than the fixed fee, got {size}");
        assert!(fee >= size, "fee {fee} below one base unit per byte of {size}");
    }

    #[test]
    fn create_then_unlock_gives_the_same_address() {
        let path = temp("create");
        let made = Wallet::create_encrypted(&path, "a password").expect("a new wallet");
        let opened = unlock(&path, "a password").expect("the right password");
        assert_eq!(address(&made), address(&opened));
        assert!(is_address(&address(&opened)));
        assert!(Wallet::is_encrypted(&path).expect("a readable file"));
    }

    #[test]
    fn add_key_keeps_every_account_in_the_file() {
        let path = temp("accounts");
        let mut wallet = create(&path, "correct horse").unwrap();
        let first = address(&wallet);
        let second = WalletKey::from_secret([3; 32]);
        let second_address = second.address.clone();
        assert_eq!(add_key(&mut wallet, second).unwrap(), 1);
        // the same key again is the same account
        assert_eq!(add_key(&mut wallet, WalletKey::from_secret([3; 32])).unwrap(), 1);
        let reopened = unlock(&path, "correct horse").unwrap();
        assert_eq!(reopened.keys.len(), 2);
        assert_eq!(address(&account(&reopened, 0).unwrap()), first);
        assert_eq!(address(&account(&reopened, 1).unwrap()), second_address);
        assert!(account(&reopened, 2).is_none());
    }

    #[test]
    fn tidy_removes_the_line_breaks_of_a_pasted_address() {
        let address = WalletKey::from_secret([5; 32]).address;
        let mut pasted = format!(" {}\n{}\r\n{} ", &address[..21], &address[21..42], &address[42..]);
        assert!(!is_address(&pasted));
        tidy(&mut pasted);
        assert_eq!(pasted, address);
        assert!(is_address(&pasted));
    }

    #[test]
    fn a_payment_that_cannot_be_built_is_explained_in_neb() {
        let message = select_error(&SelectError::Insufficient { available: 0, needed: 10_010_000 });
        assert!(message.starts_with("Not enough spendable NEB"), "{message}");
        assert!(message.contains(&format_amount(10_010_000)) && !message.contains("10010000"), "{message}");
    }

    #[test]
    fn unlock_refuses_a_wrong_password() {
        let path = temp("wrong");
        Wallet::create_encrypted(&path, "a password").expect("a new wallet");
        assert!(unlock(&path, "another").is_err());
    }

    #[test]
    fn import_keeps_the_key() {
        let (first, second) = (temp("import-a"), temp("import-b"));
        let made = Wallet::create_encrypted(&first, "one").expect("a new wallet");
        let secret = made.keys[0].secret_hex();
        let mut copy = Wallet::empty(second.display().to_string());
        copy.keys.push(WalletKey::from_text(&secret).expect("a valid secret"));
        copy.encrypt("two").expect("a writable file");
        assert_eq!(address(&unlock(&second, "two").expect("the right password")), address(&made));
    }

    #[test]
    fn amounts_and_addresses_are_checked() {
        assert!(is_amount("1.5"));
        assert!(!is_amount("0"));
        assert!(!is_amount("abc"));
        assert!(!is_address("neb1bad"));
        // the address of a key lock is an address too
        assert!(is_address(&encode_keyed_address(ADDRESS_PREFIX, &[9u8; 32])));
    }
}
