//! The upgrade of the standard address of an account (spec/pq-locks.md section 6): the address is closed to its
//! Ed25519 key, then 100 blocks later it takes a key of two parts, ML-DSA-65 and Ed25519. The address stays the same.
//!
//! The second step publishes the signing half of the old Ed25519 key. That is safe on the network where the address
//! is closed and nowhere else, so nothing here guesses the state of an address: the node must say it.
//!
//! From the seed height of the chain (section 6.6) an address that was not closed takes no Ed25519 signature alone:
//! 100 blocks later its first payment gives it the same key, and there is no step to take here.

use eframe::egui::{Align, Checkbox, Layout, Stroke, Ui};
use neb_chain::auth::Lock;
use neb_chain::keys::ALG_ED25519_ML_DSA;
use neb_chain::tx::{LOCK_MULTISIG, LOCK_SINGLE};
use neb_chain::{LockState, Transaction};
use neb_wallet::pq::{self, PROOF_FEE, PqKeys};
use neb_wallet::wallet::{DUST, OwnedUtxo};
use neb_wallet::{FEE, Wallet, WalletKey, format_amount};

use crate::ui::{GREEN, GREY, WHITE, card, text, title, wide};
use crate::{App, Msg, Screen, backend, remote};

/// Blocks between the close and the block that may attach a key (spec/pq-locks.md section 6.2).
const WAIT: u32 = 100;
/// A step that is in no block after this many blocks can be asked for again.
const RETRY: u32 = 10;

pub const NO_ANSWER: &str = "This node can't tell whether an address is closed. Use a neb-node 1.2.0 or later.";
const OTHER_NETWORK: &str = "This node is on another network. You can only upgrade an address on the main network.";
const MULTISIG: &str = "This key also holds coins at a multisig address, and the upgrade would let anyone take them. \
                        Send them away first.";
const TOO_LITTLE: &str = "The address needs one spendable coin of 0.00081 NEB or more to pay both fees.";
/// What the first payment from an address does once the seed height has passed.
pub const SEND_UPGRADES: &str = "Your first payment from this address gives it its new key, ML-DSA-65 (FIPS 204) and \
                                 Ed25519 together. It takes longer to prepare, its fee is about 0.0007 NEB, and it \
                                 makes the old Ed25519 key public.";
const TOO_LITTLE_LEFT: &str = "The address is closed. It needs one coin of 0.00071 NEB or more to pay the last fee.";

/// Where the standard address of an account stands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    /// No step can be taken now, and why.
    Blocked(&'static str),
    /// Ed25519 spends the address: it can be closed.
    Open,
    /// The address is closed. A key can be attached in block `from`.
    Waiting { from: u32 },
    /// The address is closed and the next block may attach its key.
    Finish,
    /// The address has its new key.
    Done,
    /// The seed height has passed and the address was not closed: nothing leaves it before block `from`.
    Sealed { from: u32 },
    /// The seed height has passed: the next payment from the address gives it its key.
    BySend,
}

/// The largest coin of the address of `key` that the next block may spend, when it holds `least` or more.
fn coin<'a>(key: &WalletKey, utxos: &'a [OwnedUtxo], next: u32, least: u64) -> Option<&'a OwnedUtxo> {
    utxos
        .iter()
        .filter(|u| (u.lock_type, u.lock_data) == (LOCK_SINGLE, key.lock_data) && u.mature(next) && u.amount >= least)
        .max_by_key(|u| u.amount)
}

/// The state of the address of `key` from what the node said of its lock and of the coins of the account, on a
/// chain whose seed height is `seed`.
fn judge(lock: Option<LockState>, key: &WalletKey, utxos: &[OwnedUtxo], next: u32, seed: Option<u32>) -> State {
    let multisig: u64 = utxos.iter().filter(|u| u.lock_type == LOCK_MULTISIG).map(|u| u.amount).sum();
    let from = match (lock, seed) {
        (Some(LockState::Key(_)), _) => return State::Done,
        (Some(LockState::Closed(at)), _) => Some(at.saturating_add(WAIT)),
        (None, Some(seed)) if next >= seed => {
            let from = seed.saturating_add(WAIT);
            return match () {
                () if next < from => State::Sealed { from },
                // The payment publishes the key, as the second step does.
                () if multisig > FEE => State::Blocked(MULTISIG),
                () => State::BySend,
            };
        }
        (None, _) => None,
    };
    match from {
        Some(from) if next < from => State::Waiting { from },
        // Coins worth less than a fee cannot be sent away, and anybody can put some there.
        _ if multisig > FEE => State::Blocked(MULTISIG),
        Some(_) if coin(key, utxos, next, PROOF_FEE + DUST).is_none() => State::Blocked(TOO_LITTLE_LEFT),
        Some(_) => State::Finish,
        None if coin(key, utxos, next, FEE + PROOF_FEE + DUST).is_none() => State::Blocked(TOO_LITTLE),
        None => State::Open,
    }
}

/// Asks `node` for the state of the address of `key`, and tells whether the address is closed.
pub fn state(
    node: &str,
    chain_id: &[u8; 32],
    key: &WalletKey,
    utxos: &[OwnedUtxo],
    next: u32,
    seed: Option<u32>,
) -> Result<(State, bool), String> {
    let lock: Lock = (LOCK_SINGLE, key.lock_data);
    let lock = match remote::call(node, "getlock", pq::lock_state_params(&lock)) {
        Ok(answer) => pq::read_lock_state(&answer).map_err(|e| e.to_string())?,
        Err(e) if e.ends_with("(code -32601)") => return Ok((State::Blocked(NO_ANSWER), false)),
        Err(e) => return Err(e),
    };
    let closed = matches!(lock, Some(LockState::Closed(_)));
    // A debug build upgrades on a test chain too.
    if !remote::is_mainnet(chain_id) && !cfg!(debug_assertions) {
        return Ok((State::Blocked(OTHER_NETWORK), closed));
    }
    Ok((judge(lock, key, utxos, next, seed), closed))
}

/// The transaction of the step that `state` allows.
fn step(state: State, key: &WalletKey, utxos: &[OwnedUtxo], next: u32, id: &[u8; 32]) -> Result<Transaction, String> {
    let coin = coin(key, utxos, next, 0).ok_or(TOO_LITTLE)?;
    match state {
        State::Open => pq::close(key, coin, id),
        State::Finish => pq::attach(key, coin, id, &PqKeys::of(&key.secret, id).commit(ALG_ED25519_ML_DSA)),
        _ => return Err("there is nothing to do for this address now".into()),
    }
    .map_err(|e| e.to_string())
}

/// Takes the step the user agreed to, `agreed`, and nothing else: the node is asked again first.
pub fn advance(wallet: &Wallet, node: &str, agreed: State) -> Result<String, String> {
    let key = wallet.keys.first().ok_or("the wallet has no keys")?;
    let (node, tip) = remote::reach(node)?;
    let chain_id = remote::chain_id(&node)?;
    let utxos = remote::scan(&node, tip, wallet)?.utxos;
    let (now, _) = state(&node, &chain_id, key, &utxos, tip + 1, backend::seed_rule(&node, &chain_id).0)?;
    if now != agreed {
        return Err("The address changed since the last refresh. Go back, refresh and look again.".into());
    }
    backend::submit(&node, &step(now, key, &utxos, tip + 1, &chain_id)?)
}

/// A step given to the node and not seen in a block yet.
pub struct Sent {
    pub account: usize,
    pub state: State,
    pub height: u32,
}

impl App {
    /// True while the step of the account on the screen waits for a block.
    fn step_sent(&self) -> bool {
        self.step_sent.as_ref().zip(self.balance.as_ref()).is_some_and(|(sent, balance)| {
            sent.account == self.account && sent.state == balance.upgrade && balance.height < sent.height + RETRY
        })
    }

    /// The button of the home screen that leads to the upgrade.
    pub(crate) fn upgrade_button(&mut self, ui: &mut Ui) {
        let Some(state) = self.balance.as_ref().map(|b| b.upgrade) else { return };
        let (label, main) = match state {
            State::Done | State::BySend => return,
            State::Sealed { from } => (format!("Upgrade: you can send from block {from}"), false),
            State::Finish => ("Finish the upgrade".to_string(), true),
            State::Waiting { from } => (format!("Upgrade: next step at block {from}"), false),
            State::Open | State::Blocked(_) => ("Upgrade my address".to_string(), false),
        };
        ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
            if wide(ui, &label, main, true) {
                self.only_here = false;
                self.go(Screen::Upgrade);
            }
        });
    }

    pub(crate) fn upgrade_screen(&mut self, ui: &mut Ui) {
        if title(ui, "Upgrade address") {
            self.go(Screen::Home);
            return;
        }
        let Some(balance) = self.balance.as_ref() else {
            if self.node_error.is_empty() {
                ui.spinner();
            } else {
                card(ui, |ui| ui.label(text(format!("The node did not answer.\n{}", self.node_error), 13.0, GREY)));
            }
            return;
        };
        let (state, height) = (balance.upgrade, balance.height);
        let sent = self.step_sent();
        card(ui, |ui| {
            let mut line = |s: &str, ink| ui.label(text(s, 13.0, ink));
            match state {
                _ if sent => {
                    line("Sent. It counts once it's in a block, in about a minute.", GREEN);
                }
                State::Blocked(why) => {
                    line(why, WHITE);
                }
                State::Open => {
                    let (now, end) = (format_amount(FEE), format_amount(PROOF_FEE));
                    line(
                        "After the upgrade, you spend from this address with two signatures together: ML-DSA-65 (FIPS \
                         204) and Ed25519.",
                        WHITE,
                    );
                    line("Your address and your secret key stay the same, and you can keep receiving.", GREY);
                    line(
                        "You can't send from this address for 100 blocks, about 1 hour 40 minutes. Come back here after \
                         that to finish.",
                        GREY,
                    );
                    line(&format!("Fees: {now} NEB now, {end} NEB at the end."), GREY);
                    line("You can't undo it. Older wallet versions can't send from an upgraded address.", GREY);
                    line("If you just sent a payment, wait until it's in a block.", GREY);
                }
                State::Waiting { from } => {
                    line(&format!("The address is closed. You can finish at block {from}."), WHITE);
                    line(&format!("The chain is at block {height}. You can still receive on this address."), GREY);
                }
                State::Finish => {
                    let fee = format_amount(PROOF_FEE);
                    line("The address is ready for its new key.", WHITE);
                    line(&format!("Fee: {fee} NEB. You can send again after the next block."), GREY);
                    line(
                        "This step makes the old Ed25519 key public. That key can't spend this address anymore.",
                        GREY,
                    );
                    line(
                        "The wallet trusts the node to say that the address is closed. For a large amount, use your own \
                         node.",
                        GREY,
                    );
                }
                State::Done => {
                    line("This address is upgraded: ML-DSA-65 and Ed25519 spend it together.", GREEN);
                }
                State::Sealed { from } => {
                    line(
                        &format!(
                            "This address no longer takes its Ed25519 signature alone. You can send from block {from}."
                        ),
                        WHITE,
                    );
                    line(&format!("The chain is at block {height}. You can still receive on this address."), GREY);
                    line(SEND_UPGRADES, GREY);
                }
                State::BySend => {
                    line(SEND_UPGRADES, WHITE);
                }
            }
        });
        let ask = !sent && matches!(state, State::Open | State::Finish);
        if ask {
            ui.add_space(6.0);
            let label = "I only use this key on this network, and it isn't part of a multisig address. The upgrade \
                         makes the old key public: anyone could take coins it holds anywhere else.";
            ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0_f32, GREEN);
            ui.add(Checkbox::new(&mut self.only_here, text(label, 13.0, WHITE)));
        }
        self.error_line(ui);
        ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
            if !ask {
                if wide(ui, if self.refreshing { "Asking the node..." } else { "Refresh" }, false, !self.refreshing) {
                    self.refresh(ui.ctx());
                }
                return;
            }
            let label = if state == State::Open { "Start the upgrade" } else { "Finish the upgrade" };
            if wide(ui, label, true, self.only_here && !self.busy) {
                let Some(wallet) = self.wallet.clone() else { return };
                self.busy = true;
                self.error.clear();
                let (node, account) = (self.node.clone(), self.account);
                self.spawn(ui.ctx(), move || {
                    let sent = Sent { account, state, height };
                    Msg::Upgrade(advance(&wallet, &node, state).map(|_| sent))
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use neb_chain::OutPoint;

    use super::*;

    fn output(key: &WalletKey, lock_type: u8, amount: u64) -> OwnedUtxo {
        let lock_data = if lock_type == LOCK_MULTISIG { key.multisig_lock_data } else { key.lock_data };
        let outpoint = OutPoint { txid: [amount as u8; 32], index: 0 };
        OwnedUtxo { outpoint, amount, lock_type, lock_data, height: 1, coinbase: false }
    }

    #[test]
    fn the_key_is_attached_100_blocks_after_the_close_and_not_before() {
        let key = WalletKey::from_secret([5; 32]);
        let coins = [output(&key, LOCK_SINGLE, 100_000)];
        let at = |next| judge(Some(LockState::Closed(1000)), &key, &coins, next, None);
        assert_eq!(at(1001), State::Waiting { from: 1100 });
        assert_eq!(at(1099), State::Waiting { from: 1100 });
        assert_eq!(at(1100), State::Finish);
        assert_eq!(judge(Some(LockState::Key([1; 32])), &key, &coins, 1100, None), State::Done);
    }

    // An address closed without the coin of the second fee would stay closed.
    #[test]
    fn an_address_that_cannot_pay_both_fees_is_not_closed() {
        let key = WalletKey::from_secret([5; 32]);
        let open = |amount| judge(None, &key, &[output(&key, LOCK_SINGLE, amount)], 1000, None);
        assert_eq!(open(80_999), State::Blocked(TOO_LITTLE));
        assert_eq!(open(81_000), State::Open);
        assert_eq!(judge(None, &key, &[], 1000, None), State::Blocked(TOO_LITTLE));
        let mined = OwnedUtxo { coinbase: true, height: 950, ..output(&key, LOCK_SINGLE, 100_000_000) };
        assert_eq!(judge(None, &key, &[mined], 1000, None), State::Blocked(TOO_LITTLE));
        // What the close leaves pays the attach.
        let coin = output(&key, LOCK_SINGLE, 81_000);
        let tx = step(State::Open, &key, &[coin], 1000, &[7; 32]).unwrap();
        assert!(tx.outputs[0].amount >= PROOF_FEE + DUST);
        assert_eq!((tx.outputs[0].lock_type, tx.outputs[0].lock_data), (LOCK_SINGLE, key.lock_data));
    }

    // The attach publishes the key: the multisig coins of the same key would be anybody's.
    #[test]
    fn a_key_with_multisig_coins_is_not_published() {
        let key = WalletKey::from_secret([5; 32]);
        let coins = |multisig| [output(&key, LOCK_SINGLE, 100_000), output(&key, LOCK_MULTISIG, multisig)];
        assert_eq!(judge(None, &key, &coins(FEE + 1), 1000, None), State::Blocked(MULTISIG));
        assert_eq!(judge(Some(LockState::Closed(1)), &key, &coins(FEE + 1), 1000, None), State::Blocked(MULTISIG));
        assert_eq!(judge(Some(LockState::Closed(1)), &key, &coins(FEE), 1000, None), State::Finish);
    }

    // From the seed height an address that was not closed waits 100 blocks, then its first payment upgrades it.
    #[test]
    fn past_the_seed_height_an_open_address_has_no_step_to_take() {
        let key = WalletKey::from_secret([5; 32]);
        let coins = |multisig| [output(&key, LOCK_SINGLE, 100_000), output(&key, LOCK_MULTISIG, multisig)];
        let at = |next, multisig| judge(None, &key, &coins(multisig), next, Some(2000));
        assert_eq!(at(1999, 0), State::Open);
        assert_eq!(at(2000, 0), State::Sealed { from: 2100 });
        assert_eq!(at(2099, FEE + 1), State::Sealed { from: 2100 });
        assert_eq!(at(2100, FEE), State::BySend);
        assert_eq!(at(2100, FEE + 1), State::Blocked(MULTISIG));
        // An address closed before the height keeps its two steps.
        let closed = |next| judge(Some(LockState::Closed(1990)), &key, &coins(0), next, Some(2000));
        assert_eq!((closed(2089), closed(2090)), (State::Waiting { from: 2090 }, State::Finish));
        for state in [State::Sealed { from: 2100 }, State::BySend] {
            assert!(step(state, &key, &coins(0), 2050, &[7; 32]).is_err());
        }
    }

    #[test]
    fn no_transaction_is_made_while_the_address_waits() {
        let key = WalletKey::from_secret([5; 32]);
        let coins = [output(&key, LOCK_SINGLE, 100_000)];
        for state in [State::Waiting { from: 1100 }, State::Done, State::Blocked(NO_ANSWER)] {
            assert!(step(state, &key, &coins, 1050, &[7; 32]).is_err());
        }
    }
}
