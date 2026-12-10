//! Settlement tests that move real tokens: the victims-first slash and the
//! batched settlement. Every collateral contract is a stub that holds real
//! tokens and pays them out, so each test can check that every stroop is
//! accounted for.

extern crate std;

use super::*;
use soroban_sdk::testutils::{Address as _, Ledger as _};
use std::vec::Vec as StdVec;

#[contracttype]
enum K {
    Token,
    Balance,
    Allocation,
    Accrued,
    Closed,
    Freeze,
    Invalid,
    Claimed,
    PvTreasury,
}

/// A token with the two functions this contract uses (`transfer`,
/// `balance`), a `mint`, and a block list: a transfer TO a blocked address
/// panics, the way a SAC transfer to a G-account without a trustline does.
#[contract]
pub struct BlockToken;

#[contracttype]
enum T {
    Bal(Address),
    Blocked(Address),
}

#[contractimpl]
impl BlockToken {
    pub fn mint(env: Env, to: Address, amount: i128) {
        let b = Self::balance(env.clone(), to.clone());
        env.storage().persistent().set(&T::Bal(to), &(b + amount));
    }
    pub fn block(env: Env, who: Address) {
        env.storage().persistent().set(&T::Blocked(who), &true);
    }
    pub fn balance(env: Env, id: Address) -> i128 {
        env.storage().persistent().get(&T::Bal(id)).unwrap_or(0)
    }
    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        from.require_auth();
        if env.storage().persistent().has(&T::Blocked(to.clone())) {
            panic!("cannot_receive");
        }
        let fb = Self::balance(env.clone(), from.clone());
        assert!(amount >= 0 && amount <= fb);
        env.storage()
            .persistent()
            .set(&T::Bal(from), &(fb - amount));
        let tb = Self::balance(env.clone(), to.clone());
        env.storage().persistent().set(&T::Bal(to), &(tb + amount));
    }
}

fn send(env: &Env, to: &Address, amount: i128) {
    let token: Address = env.storage().instance().get(&K::Token).unwrap();
    token::Client::new(env, &token).transfer(&env.current_contract_address(), to, &amount);
}

/// Registry: a Verified certificate claiming a settable reserve, with a freeze
/// it records and an invalidation it records.
#[contract]
pub struct MoneyRegistry;

#[contractimpl]
impl MoneyRegistry {
    pub fn set_claimed(env: Env, claimed: i128) {
        env.storage().instance().set(&K::Claimed, &claimed);
    }
    pub fn is_cert_verified(env: Env, _cert_id: u64) -> bool {
        !env.storage().instance().has(&K::Invalid)
    }
    pub fn get_cert_reserve(env: Env, _cert_id: u64) -> i128 {
        env.storage().instance().get(&K::Claimed).unwrap_or(0)
    }
    pub fn get_cert_settlement_deadline(_env: Env, _cert_id: u64) -> u64 {
        u64::MAX
    }
    pub fn set_claim_freeze(env: Env, _cert_id: u64, until: u64) {
        env.storage().instance().set(&K::Freeze, &until);
    }
    pub fn get_claim_freeze(env: Env, _cert_id: u64) -> u64 {
        env.storage().instance().get(&K::Freeze).unwrap_or(0)
    }
    pub fn invalidate(env: Env, _cert_id: u64) {
        env.storage().instance().set(&K::Invalid, &true);
    }
    pub fn is_invalid(env: Env) -> bool {
        env.storage().instance().has(&K::Invalid)
    }
}

/// Reserve vault: holds the reserve in real tokens and pays it out.
#[contract]
pub struct MoneyVault;

#[contractimpl]
impl MoneyVault {
    pub fn vault_init(env: Env, token: Address, balance: i128) {
        env.storage().instance().set(&K::Token, &token);
        env.storage().instance().set(&K::Balance, &balance);
    }
    pub fn get_balance(env: Env, _cert_id: u64) -> i128 {
        env.storage().instance().get(&K::Balance).unwrap_or(0)
    }
    pub fn pay_from_reserve(env: Env, _cert_id: u64, to: Address, amount: i128) {
        let balance: i128 = env.storage().instance().get(&K::Balance).unwrap();
        assert!(amount > 0 && amount <= balance);
        send(&env, &to, amount);
        env.storage()
            .instance()
            .set(&K::Balance, &(balance - amount));
    }
}

/// Auditor staking: holds the allocation in real tokens; a slash pays
/// whatever address it is given.
#[contract]
pub struct MoneyStaking;

#[contractimpl]
impl MoneyStaking {
    pub fn staking_init(env: Env, token: Address, allocation: i128) {
        env.storage().instance().set(&K::Token, &token);
        env.storage().instance().set(&K::Allocation, &allocation);
    }
    pub fn get_allocation(env: Env, _cert_id: u64) -> i128 {
        env.storage().instance().get(&K::Allocation).unwrap_or(0)
    }
    pub fn slash_allocation(env: Env, _cert_id: u64, to: Address, amount: i128) {
        let allocation: i128 = env.storage().instance().get(&K::Allocation).unwrap();
        assert!(amount > 0 && amount <= allocation);
        send(&env, &to, amount);
        env.storage()
            .instance()
            .set(&K::Allocation, &(allocation - amount));
    }
    pub fn retire_allocation(_env: Env, _cert_id: u64) {}
}

/// Premium vault: holds the accrued-but-unclaimed premium; `forfeit` sends up
/// to the cap to the named recipient and the rest to its own treasury.
#[contract]
pub struct MoneyPremium;

#[contractimpl]
impl MoneyPremium {
    pub fn premium_init(env: Env, token: Address, accrued: i128, pv_treasury: Address) {
        env.storage().instance().set(&K::Token, &token);
        env.storage().instance().set(&K::Accrued, &accrued);
        env.storage().instance().set(&K::PvTreasury, &pv_treasury);
    }
    pub fn forfeit(env: Env, _cert_id: u64, to: Address, cap: i128) -> i128 {
        if env.storage().instance().has(&K::Closed) {
            return 0;
        }
        env.storage().instance().set(&K::Closed, &true);
        let accrued: i128 = env.storage().instance().get(&K::Accrued).unwrap();
        let to_victim = if accrued < cap { accrued } else { cap };
        if to_victim > 0 {
            send(&env, &to, to_victim);
        }
        if accrued - to_victim > 0 {
            let t: Address = env.storage().instance().get(&K::PvTreasury).unwrap();
            send(&env, &t, accrued - to_victim);
        }
        to_victim
    }
    pub fn terminate(env: Env, _cert_id: u64) -> i128 {
        env.storage().instance().set(&K::Closed, &true);
        0
    }
}

pub const STAKE: i128 = 10;

/// One claim to seed into the window.
#[derive(Clone)]
pub struct Spec {
    pub proof: ProofType,
    pub harm: i128,
    pub arbitrated: bool,
    pub adjudicated: bool,
    pub proven: bool,
}

/// An arbiter-upheld claim with the given assessed harm.
pub fn upheld(harm: i128) -> Spec {
    Spec {
        proof: ProofType::FakeSignature,
        harm,
        arbitrated: true,
        adjudicated: true,
        proven: true,
    }
}

/// A claim the arbiter ruled false.
pub fn ruled_false() -> Spec {
    Spec {
        proof: ProofType::FakeSignature,
        harm: 0,
        arbitrated: true,
        adjudicated: true,
        proven: false,
    }
}

/// A claim the arbiter never ruled on.
pub fn unruled() -> Spec {
    Spec {
        proof: ProofType::FakeSignature,
        harm: 0,
        arbitrated: false,
        adjudicated: false,
        proven: false,
    }
}

/// A predicate-only `InsufficientReserve` claim proven at filing.
pub fn shortfall_claim(harm: i128) -> Spec {
    Spec {
        proof: ProofType::InsufficientReserve,
        harm,
        arbitrated: false,
        adjudicated: true,
        proven: true,
    }
}

pub struct Seeded {
    pub id: u64,
    pub challenger: Address,
    pub victim: Address,
}

pub struct World<'a> {
    pub env: Env,
    pub cm: ChallengeManagerClient<'a>,
    pub cm_id: Address,
    pub token: Address,
    pub treasury: Address,
    pub pv_treasury: Address,
    pub registry: Address,
    pub vault: Address,
    pub staking: Address,
    pub premium: Option<Address>,
    pub arbiter: Address,
}

impl World<'_> {
    /// `claimed` is the certificate's claimed reserve (for the shortfall
    /// predicate's live check); `reserve`, `allocation` and `accrued` are the
    /// real tokens each collateral contract holds. `accrued = None` deploys no
    /// premium vault.
    pub fn new(claimed: i128, reserve: i128, allocation: i128, accrued: Option<i128>) -> Self {
        let env = Env::default();
        env.mock_all_auths();
        env.cost_estimate().budget().reset_unlimited();
        let token = env.register(BlockToken, ());
        let mint = BlockTokenClient::new(&env, &token);

        let registry = env.register(MoneyRegistry, ());
        MoneyRegistryClient::new(&env, &registry).set_claimed(&claimed);
        let vault = env.register(MoneyVault, ());
        MoneyVaultClient::new(&env, &vault).vault_init(&token, &reserve);
        mint.mint(&vault, &reserve);
        let staking = env.register(MoneyStaking, ());
        MoneyStakingClient::new(&env, &staking).staking_init(&token, &allocation);
        mint.mint(&staking, &allocation);

        let treasury = Address::generate(&env);
        let pv_treasury = Address::generate(&env);
        let arbiter = Address::generate(&env);
        let premium = accrued.map(|a| {
            let pv = env.register(MoneyPremium, ());
            MoneyPremiumClient::new(&env, &pv).premium_init(&token, &a, &pv_treasury);
            mint.mint(&pv, &a);
            pv
        });
        let cm_id = env.register(
            ChallengeManager,
            ChallengeManagerArgs::__constructor(
                &registry,
                &staking,
                &vault,
                &Address::generate(&env),
                &token,
                &arbiter,
                &treasury,
                &STAKE,
                &Address::generate(&env),
                &premium,
            ),
        );
        let cm = ChallengeManagerClient::new(&env, &cm_id);
        World {
            env,
            cm,
            cm_id,
            token,
            treasury,
            pv_treasury,
            registry,
            vault,
            staking,
            premium,
            arbiter,
        }
    }

    /// Seed claims straight into the open window of certificate 1, with their
    /// bonds held by the ChallengeManager. Ids are `first_id..`.
    pub fn seed(&self, specs: &[Spec]) -> StdVec<Seeded> {
        self.seed_on(1, specs)
    }

    /// `seed`, for any certificate id. (The collateral stubs are shared by
    /// every certificate.)
    pub fn seed_on(&self, cert: u64, specs: &[Spec]) -> StdVec<Seeded> {
        let env = &self.env;
        let mut out = StdVec::new();
        let first = self.cm.get_challenge_count() + 1;
        BlockTokenClient::new(env, &self.token).mint(&self.cm_id, &(STAKE * specs.len() as i128));
        env.as_contract(&self.cm_id, || {
            let mut w: ClaimWindow = env
                .storage()
                .persistent()
                .get(&DataKey::Window(cert))
                .unwrap_or(ClaimWindow {
                    cert_id: cert,
                    opened_at: 0,
                    closes_at: CLAIM_WINDOW_SECONDS,
                    claims: Vec::new(env),
                });
            for (i, s) in specs.iter().enumerate() {
                let id = first + i as u64;
                let challenger = Address::generate(env);
                let victim = Address::generate(env);
                env.storage().persistent().set(
                    &DataKey::Challenge(id),
                    &Challenge {
                        challenger: challenger.clone(),
                        cert_id: cert,
                        proof_type: s.proof.clone(),
                        victim: victim.clone(),
                        stake: STAKE,
                        verdict: Verdict::Pending,
                        filed_at: 0,
                        proven: s.proven,
                        harm: s.harm,
                        adjudicated: s.adjudicated,
                        arbitrated: s.arbitrated,
                    },
                );
                w.claims.push_back(id);
                out.push(Seeded {
                    id,
                    challenger,
                    victim,
                });
            }
            env.storage().persistent().set(&DataKey::Window(cert), &w);
            let held: i128 = env
                .storage()
                .instance()
                .get(&DataKey::BondsHeld)
                .unwrap_or(0);
            env.storage()
                .instance()
                .set(&DataKey::BondsHeld, &(held + STAKE * specs.len() as i128));
            env.storage()
                .instance()
                .set(&DataKey::ChallengeCount, &(first - 1 + specs.len() as u64));
        });
        // A window holding a proven claim is frozen until settled.
        MoneyRegistryClient::new(env, &self.registry).set_claim_freeze(&1u64, &u64::MAX);
        out
    }

    /// Make `who` unable to receive tokens.
    pub fn block(&self, who: &Address) {
        BlockTokenClient::new(&self.env, &self.token).block(who);
    }

    /// What `who` has been paid: credited by settlement and not yet
    /// withdrawn, plus anything already in its hands.
    pub fn owed(&self, who: &Address) -> i128 {
        self.cm.payout_of(who) + self.balance(who)
    }

    /// Every seeded party and the treasury withdraws what it is owed.
    pub fn withdraw_all(&self, seeded: &[Seeded]) {
        self.cm.withdraw_payout(&self.treasury);
        for s in seeded {
            self.cm.withdraw_payout(&s.challenger);
            self.cm.withdraw_payout(&s.victim);
        }
    }

    pub fn balance(&self, who: &Address) -> i128 {
        token::Client::new(&self.env, &self.token).balance(who)
    }

    pub fn freeze(&self) -> u64 {
        MoneyRegistryClient::new(&self.env, &self.registry).get_claim_freeze(&1u64)
    }

    pub fn invalid(&self) -> bool {
        MoneyRegistryClient::new(&self.env, &self.registry).is_invalid()
    }

    /// Every address that can hold this test's tokens.
    pub fn total(&self, seeded: &[Seeded]) -> i128 {
        let mut sum = self.balance(&self.vault)
            + self.balance(&self.staking)
            + self.balance(&self.cm_id)
            + self.balance(&self.treasury)
            + self.balance(&self.pv_treasury);
        if let Some(pv) = &self.premium {
            sum += self.balance(pv);
        }
        for s in seeded {
            sum += self.balance(&s.challenger) + self.balance(&s.victim);
        }
        sum
    }

    /// Call `close_window` until the window is gone, returning the number of
    /// calls. Checks between calls that the window still reads as open and
    /// the certificate stays frozen.
    pub fn settle(&self) -> u32 {
        self.env.ledger().set_timestamp(CLAIM_WINDOW_SECONDS);
        let mut calls = 0;
        loop {
            self.cm.close_window(&1u64);
            calls += 1;
            if self.cm.window_closes_at(&1u64) == 0 {
                return calls;
            }
            assert_eq!(self.freeze(), u64::MAX);
            assert!(!self.cm.is_settled(&1u64));
            assert!(calls < 1_000);
        }
    }
}

// ---- Decision A: arbiter-assessed victims are paid from the slash first ----

/// Victims assessed at 600 + 400 = 1,000 against a reserve of 100 and an
/// allocation of 600. The reserve pays them 100; the slash of 600 then goes to
/// their UNPAID assessed harm, pro rata, before the treasury sees a stroop.
#[test]
fn test_the_slash_pays_unpaid_assessed_victims_before_the_treasury() {
    let w = World::new(0, 100, 600, None);
    let seeded = w.seed(&[upheld(600), upheld(400)]);
    let before = w.total(&seeded);

    w.settle();

    // 60 + 360 and 40 + 240: the reserve's 100 and the slash's 600, each split
    // 60:40 by assessed harm.
    assert_eq!(w.owed(&seeded[0].victim), 420);
    assert_eq!(w.owed(&seeded[1].victim), 280);
    assert_eq!(w.owed(&w.treasury), 0);
    assert_eq!(w.balance(&w.staking), 0);
    assert_eq!(w.balance(&w.vault), 0);
    for s in &seeded {
        assert_eq!(w.owed(&s.challenger), STAKE);
    }
    // Everything is credited and still held here until withdrawn.
    assert_eq!(w.balance(&w.cm_id), 700 + 2 * STAKE);
    w.withdraw_all(&seeded);
    assert_eq!(w.balance(&seeded[0].victim), 420);
    assert_eq!(w.balance(&seeded[1].victim), 280);
    assert_eq!(w.balance(&w.cm_id), 0);
    assert_eq!(w.total(&seeded), before);
    assert!(w.invalid());
    assert_eq!(w.freeze(), 0);
}

/// Mixed window: an assessed victim (harm 300) and a predicate-only shortfall
/// claim (harm 900, claimed 1,000 against a reserve of 100). The victim is
/// made whole up to the assessed 300 — 100 from the reserve, 200 from the
/// slash — and the rest of the slash goes to the treasury.
#[test]
fn test_the_slash_stops_at_the_assessed_harm_and_the_rest_goes_to_treasury() {
    let w = World::new(1_000, 100, 600, None);
    let seeded = w.seed(&[upheld(300), shortfall_claim(900)]);
    let before = w.total(&seeded);

    w.settle();

    assert_eq!(w.owed(&seeded[0].victim), 300);
    assert_eq!(w.owed(&seeded[1].victim), 0);
    assert_eq!(w.owed(&w.treasury), 400);
    assert_eq!(w.balance(&w.staking), 0);
    assert_eq!(w.total(&seeded), before);
}

/// R2 still holds: a predicate-only proof names no victim, so the whole slash
/// goes to the treasury.
#[test]
fn test_a_predicate_only_slash_goes_entirely_to_the_treasury() {
    let w = World::new(1_000, 100, 600, None);
    let seeded = w.seed(&[shortfall_claim(900), shortfall_claim(900)]);
    let before = w.total(&seeded);

    w.settle();

    // payable = min(900, 100 + 600) = 700: the reserve's 100 and the slash's
    // 600, all to the treasury.
    assert_eq!(w.owed(&w.treasury), 700);
    for s in &seeded {
        assert_eq!(w.owed(&s.victim), 0);
        assert_eq!(w.owed(&s.challenger), STAKE);
    }
    assert_eq!(w.total(&seeded), before);
}

// ---- Decision B: settlement runs in bounded steps ---------------------------

/// Claim visits one scanning or paying call may make. Mirrors
/// `SETTLE_STEP_CLAIMS`.
const STEP: u32 = 7;

/// Calls a window of `n` claims takes: scan, price (alone), pay, finish
/// (alone).
fn calls_for(n: usize) -> u32 {
    2 * (n as u32).div_ceil(STEP) + 2
}

/// What every address should end up holding, worked out from the waterfall's
/// definition in one pass over the whole window — the single-transaction
/// settlement the batched one must reproduce exactly.
struct Expected {
    challenger: StdVec<i128>,
    victim: StdVec<i128>,
    treasury: i128,
    pv_treasury: i128,
    settled: bool,
}

fn share(pool: i128, w: i128, total: i128) -> i128 {
    if pool <= 0 || total <= 0 {
        0
    } else {
        pool * w / total
    }
}

#[allow(clippy::needless_range_loop)]
fn reference(
    specs: &[Spec],
    claimed: i128,
    reserve: i128,
    allocation: i128,
    accrued: Option<i128>,
) -> Expected {
    let n = specs.len();
    let mut challenger = std::vec![0i128; n];
    let mut victim = std::vec![0i128; n];
    let live_shortfall = claimed > reserve;
    let admitted: StdVec<bool> = specs
        .iter()
        .map(|s| {
            s.adjudicated
                && s.proven
                && match s.proof {
                    ProofType::InsufficientReserve => live_shortfall,
                    _ => true,
                }
        })
        .collect();
    let mut rejected = 0i128;
    for (i, s) in specs.iter().enumerate() {
        if !s.adjudicated && i != 0 {
            // Never ruled, but joined a window another claim opened (the
            // opener is the first claim seeded): the bond comes back.
            challenger[i] += STAKE;
        } else if !s.proven {
            // Ruled false, false at filing, or never ruled and opened the
            // window: forfeited.
            rejected += STAKE;
        } else {
            challenger[i] += STAKE;
        }
    }
    let mut shortfall = 0;
    let mut group = 0;
    for (i, s) in specs.iter().enumerate() {
        if admitted[i] && !s.arbitrated && s.proof == ProofType::InsufficientReserve {
            group += 1;
            shortfall = shortfall.max(s.harm);
        }
    }
    let weight = |i: usize| -> i128 {
        let s = &specs[i];
        if !admitted[i] {
            0
        } else if s.arbitrated {
            s.harm
        } else if s.proof == ProofType::InsufficientReserve {
            shortfall / group
        } else {
            0
        }
    };
    let vweight = |i: usize| {
        if admitted[i] && specs[i].arbitrated {
            specs[i].harm
        } else {
            0
        }
    };
    let total: i128 = (0..n).map(weight).sum();
    let a: i128 = (0..n).map(vweight).sum();
    let any = admitted.iter().any(|x| *x);
    let mut treasury = 0;
    let mut pv_treasury = 0;
    if any && total > 0 {
        let payable = total.min(reserve + allocation);
        let draw = payable.min(reserve);
        let victim_pool = draw.min(a);
        let mut paid = 0;
        for i in 0..n {
            let v = share(victim_pool, vweight(i), a);
            victim[i] += v;
            paid += v;
        }
        treasury += draw - paid;
        let fee_pool = (total * CHALLENGER_FEE_BPS / 10_000).min(reserve - draw);
        let mut fee_paid = 0;
        for i in 0..n {
            let f = share(fee_pool, weight(i), total);
            challenger[i] += f;
            fee_paid += f;
        }
        treasury += fee_pool - fee_paid;
        let slash = (payable - draw).min(allocation);
        let slash_victims = slash.min(a - victim_pool);
        let mut handed = 0;
        for i in 0..n {
            let v = share(slash_victims, vweight(i), a);
            victim[i] += v;
            handed += v;
        }
        treasury += slash - handed;
        if let Some(acc) = accrued {
            let cap = a - victim_pool - slash_victims;
            let received = acc.min(cap);
            pv_treasury += acc - received;
            let mut handed = 0;
            for i in 0..n {
                let v = share(received, vweight(i), a);
                victim[i] += v;
                handed += v;
            }
            treasury += received - handed;
        }
    } else if any {
        let count = admitted.iter().filter(|x| **x).count() as i128;
        let bounty = HYGIENE_BOUNTY.min(rejected);
        for i in 0..n {
            if admitted[i] {
                challenger[i] += bounty / count;
            }
        }
    }
    Expected {
        challenger,
        victim,
        treasury,
        pv_treasury,
        settled: any,
    }
}

/// 3 × STEP + 1 claims of every kind: upheld with assorted harms, ruled
/// false, never ruled, and predicate-only shortfall claims.
fn mixed_window() -> StdVec<Spec> {
    (0..(3 * STEP + 1) as i128)
        .map(|i| match i % 5 {
            0 => shortfall_claim(900 + i),
            1 => ruled_false(),
            2 => unruled(),
            _ => upheld(100 + 7 * i),
        })
        .collect()
}

fn check_batched(
    specs: &[Spec],
    claimed: i128,
    reserve: i128,
    allocation: i128,
    accrued: Option<i128>,
) {
    assert_eq!(STEP, SETTLE_STEP_CLAIMS);
    let w = World::new(claimed, reserve, allocation, accrued);
    let seeded = w.seed(specs);
    let before = w.total(&seeded);
    let expect = reference(specs, claimed, reserve, allocation, accrued);

    let calls = w.settle();

    // Every claim is visited twice — once to scan the window, once to pay
    // it — at most STEP visits per call, plus one call each for `price` and
    // `finish`.
    assert_eq!(calls, calls_for(specs.len()));
    for (i, s) in seeded.iter().enumerate() {
        assert_eq!(
            w.owed(&s.challenger),
            expect.challenger[i],
            "challenger {i}"
        );
        assert_eq!(w.owed(&s.victim), expect.victim[i], "victim {i}");
        assert!(w.cm.get_challenge(&s.id).verdict != Verdict::Pending);
    }
    assert_eq!(w.owed(&w.treasury), expect.treasury);
    assert_eq!(w.balance(&w.pv_treasury), expect.pv_treasury);
    assert_eq!(w.cm.is_settled(&1u64), expect.settled);
    assert_eq!(w.invalid(), expect.settled);
    assert_eq!(w.freeze(), 0);
    assert_eq!(w.cm.get_bonds_held(), 0);
    assert_eq!(w.total(&seeded), before);

    // Everyone withdraws: each balance is exactly what the reference says,
    // a second withdrawal sends nothing, and all this contract still holds
    // is the bounty pool (this window's forfeited bonds, less any bounty).
    w.withdraw_all(&seeded);
    for (i, s) in seeded.iter().enumerate() {
        assert_eq!(w.balance(&s.challenger), expect.challenger[i]);
        assert_eq!(w.balance(&s.victim), expect.victim[i]);
        assert_eq!(w.cm.withdraw_payout(&s.challenger), 0);
        assert_eq!(w.cm.payout_of(&s.victim), 0);
    }
    assert_eq!(w.balance(&w.treasury), expect.treasury);
    assert_eq!(w.balance(&w.cm_id), w.cm.get_bounty_pool());
    assert_eq!(w.total(&seeded), before);
}

/// A rich reserve: victims are paid from it in full, the challengers' fee is
/// paid from what is left, nothing is slashed.
#[test]
fn test_a_large_window_settles_in_steps_with_fees() {
    check_batched(&mixed_window(), 1_000_000, 50_000, 30_000, Some(5_000));
}

/// A thin reserve: victims get the reserve, then the slash, then the
/// premium; the treasury gets what is left.
#[test]
fn test_a_large_window_settles_in_steps_with_a_slash_and_premium() {
    check_batched(&mixed_window(), 1_000_000, 1_000, 1_500, Some(700));
}

/// No harm anywhere: hygiene mode, paid from bonds forfeited in this very
/// window, across steps.
#[test]
fn test_a_large_hygiene_window_settles_in_steps() {
    let specs: StdVec<Spec> = (0..(3 * STEP + 1))
        .map(|i| if i % 3 == 0 { upheld(0) } else { ruled_false() })
        .collect();
    check_batched(&specs, 0, 1_000, 1_000, None);
}

fn predicate_false() -> Spec {
    Spec {
        proof: ProofType::InsufficientReserve,
        harm: 0,
        arbitrated: false,
        adjudicated: true,
        proven: false,
    }
}

/// An early close over the largest window it accepts (STEP claims, all
/// already wrong) still runs in steps: scan, price, pay, finish. Once it has
/// started nothing may join the window and the arbiter may not rule on
/// anything in it, and at the end every bond is forfeited, the certificate
/// lives and the freeze lifts.
#[test]
fn test_an_early_close_runs_in_steps() {
    let w = World::new(0, 1_000, 1_000, None);
    let specs: StdVec<Spec> = (0..STEP)
        .map(|i| {
            if i % 2 == 0 {
                ruled_false()
            } else {
                predicate_false()
            }
        })
        .collect();
    let seeded = w.seed(&specs);
    let key = seeded[0].id;

    w.cm.close_window_early(&key);
    assert!(w.cm.window_closes_at(&1u64) != 0);
    assert!(w
        .cm
        .try_challenge(
            &Address::generate(&w.env),
            &1u64,
            &ProofType::FakeSignature,
            &Address::generate(&w.env),
            &STAKE,
        )
        .is_err());
    assert!(w
        .cm
        .try_resolve_by_arbiter(&seeded[1].id, &false, &0i128, &w.arbiter)
        .is_err());

    let mut calls = 1;
    while w.cm.window_closes_at(&1u64) != 0 {
        assert_eq!(w.freeze(), u64::MAX);
        w.cm.close_window_early(&key);
        calls += 1;
    }
    assert_eq!(calls, calls_for(specs.len()));
    for s in &seeded {
        assert!(w.cm.get_challenge(&s.id).verdict == Verdict::ChallengeFails);
    }
    assert_eq!(w.freeze(), 0);
    assert!(!w.cm.is_settled(&1u64));
    assert!(!w.invalid());
    assert_eq!(w.cm.get_bonds_held(), 0);
    assert_eq!(w.cm.get_bounty_pool(), STAKE * specs.len() as i128);
}

/// A window larger than one scanning step cannot be closed early: the
/// live-claim check must be complete inside the arbiter's own call. Here the
/// live claim sits at index STEP, past what one step reads. The early close
/// is refused, nothing is recorded, and the window goes on accepting claims
/// and rulings; it settles normally from `closes_at`.
#[test]
fn test_an_early_close_of_a_window_larger_than_one_step_is_refused() {
    let w = World::new(0, 1_000, 1_000, None);
    let mut specs: StdVec<Spec> = (0..=STEP).map(|_| ruled_false()).collect();
    let live = STEP as usize;
    specs[live] = unruled();
    let seeded = w.seed(&specs);
    let key = seeded[0].id;

    let err = w.cm.try_close_window_early(&key);
    assert!(err.is_err());

    // Nothing started: claims and rulings still go through.
    w.cm.resolve_by_arbiter(&seeded[live].id, &false, &0i128, &w.arbiter);
    let joiner = Address::generate(&w.env);
    BlockTokenClient::new(&w.env, &w.token).mint(&joiner, &STAKE);
    w.cm.challenge(
        &joiner,
        &1u64,
        &ProofType::FakeSignature,
        &Address::generate(&w.env),
        &STAKE,
    );
    assert_eq!(
        w.cm.get_window(&1u64).unwrap().claims.len(),
        specs.len() as u32 + 1
    );
    // ...and the refusal is the size rule, even now that no claim is live.
    assert!(w.cm.try_close_window_early(&key).is_err());
}

#[test]
#[should_panic(expected = "window_too_large_to_close_early")]
fn test_the_early_close_size_refusal_is_named() {
    let w = World::new(0, 1_000, 1_000, None);
    let specs: StdVec<Spec> = (0..=STEP).map(|_| ruled_false()).collect();
    let seeded = w.seed(&specs);
    w.cm.close_window_early(&seeded[0].id);
}

/// A one-claim window and a half-step window both take four calls: scan,
/// price, pay, finish — and still pay exactly the reference amounts.
#[test]
fn test_small_windows_take_four_calls() {
    assert_eq!(calls_for(1), 4);
    assert_eq!(calls_for(STEP as usize / 2), 4);
    check_batched(&[upheld(300)], 0, 100, 600, Some(50));
    let half: StdVec<Spec> = (0..STEP as i128 / 2).map(|i| upheld(100 + i)).collect();
    check_batched(&half, 0, 100, 600, Some(50));
}

/// `price` and `finish` are calls of their own: the call that sizes the pots
/// visits no claim, and the call that finishes visits no claim either.
#[test]
fn test_price_and_finish_visit_no_claims() {
    let w = World::new(0, 100, 600, None);
    let specs: StdVec<Spec> = (0..STEP as i128).map(|i| upheld(100 + i)).collect();
    let seeded = w.seed(&specs);
    let before = w.total(&seeded);
    let pending = |w: &World| {
        seeded
            .iter()
            .filter(|s| w.cm.get_challenge(&s.id).verdict == Verdict::Pending)
            .count()
    };
    w.env.ledger().set_timestamp(CLAIM_WINDOW_SECONDS);

    // Scan: reads every claim, moves nothing.
    w.cm.close_window(&1u64);
    assert_eq!(pending(&w), STEP as usize);
    assert_eq!(w.balance(&w.staking), 600);
    assert_eq!(w.balance(&w.vault), 100);

    // Price, alone: the reserve draw and the slash are collected, no claim
    // is visited. The assessed harm exceeds the reserve of 100, so the whole
    // reserve is drawn and the slash is the rest, up to the allocation.
    let harm: i128 = (0..STEP as i128).map(|i| 100 + i).sum();
    let slash = (harm - 100).min(600);
    w.cm.close_window(&1u64);
    assert_eq!(pending(&w), STEP as usize);
    assert_eq!(w.balance(&w.vault), 0);
    assert_eq!(w.balance(&w.staking), 600 - slash);
    assert_eq!(w.balance(&w.cm_id), 100 + slash + STAKE * STEP as i128);

    // Pay: every claim is final, but the window is still open and frozen.
    w.cm.close_window(&1u64);
    assert_eq!(pending(&w), 0);
    assert!(w.cm.window_closes_at(&1u64) != 0);
    assert_eq!(w.freeze(), u64::MAX);
    assert!(!w.cm.is_settled(&1u64));
    assert!(!w.invalid());

    // Finish, alone: no claim changes, the certificate is settled.
    let victims: StdVec<i128> = seeded.iter().map(|s| w.owed(&s.victim)).collect();
    w.cm.close_window(&1u64);
    for (s, v) in seeded.iter().zip(victims) {
        assert_eq!(w.owed(&s.victim), v);
        assert!(w.cm.get_challenge(&s.id).verdict == Verdict::ChallengeWins);
    }
    assert_eq!(w.cm.window_closes_at(&1u64), 0);
    assert_eq!(w.freeze(), 0);
    assert!(w.cm.is_settled(&1u64));
    assert!(w.invalid());
    assert_eq!(w.total(&seeded), before);
}

// ---- No push to an individual can block a settlement ------------------------

/// A victim and a challenger who cannot receive tokens (a G-account without
/// a trustline, say) do not stop the window settling: settlement credits
/// them instead of pushing to them.
#[test]
fn test_a_recipient_that_cannot_receive_does_not_block_settlement() {
    let w = World::new(1_000, 100, 600, Some(50));
    let seeded = w.seed(&[upheld(600), upheld(400), shortfall_claim(900)]);
    w.block(&seeded[0].victim);
    w.block(&seeded[1].challenger);
    w.block(&seeded[2].challenger);

    w.settle();

    assert_eq!(w.cm.window_closes_at(&1u64), 0);
    assert_eq!(w.freeze(), 0);
    assert!(w.cm.is_settled(&1u64));
    for s in &seeded {
        assert!(w.cm.get_challenge(&s.id).verdict == Verdict::ChallengeWins);
    }
}

/// After that settlement, everyone who can receive withdraws; a blocked
/// address's withdrawal fails for it alone and leaves its credit intact.
/// Withdrawal needs the recipient's own authorisation, and is idempotent.
#[test]
fn test_payouts_are_withdrawn_by_their_owners_only() {
    let w = World::new(1_000, 100, 600, Some(50));
    let seeded = w.seed(&[upheld(600), upheld(400), shortfall_claim(900)]);
    let before = w.total(&seeded);
    let expect = reference(
        &[upheld(600), upheld(400), shortfall_claim(900)],
        1_000,
        100,
        600,
        Some(50),
    );
    let blocked = seeded[0].victim.clone();
    w.block(&blocked);
    w.settle();

    // Every credit matches the reference, blocked or not.
    for (i, s) in seeded.iter().enumerate() {
        assert_eq!(w.cm.payout_of(&s.challenger), expect.challenger[i]);
        assert_eq!(w.cm.payout_of(&s.victim), expect.victim[i]);
    }
    assert_eq!(w.cm.payout_of(&w.treasury), expect.treasury);

    // Nobody can withdraw someone else's credit.
    w.env.set_auths(&[]);
    assert!(w.cm.try_withdraw_payout(&seeded[1].victim).is_err());
    w.env.mock_all_auths();

    // The blocked victim's withdrawal fails, and keeps its credit.
    assert!(w.cm.try_withdraw_payout(&blocked).is_err());
    assert_eq!(w.cm.payout_of(&blocked), expect.victim[0]);

    // Everyone else is paid, once.
    assert_eq!(w.cm.withdraw_payout(&seeded[1].victim), expect.victim[1]);
    assert_eq!(w.cm.withdraw_payout(&seeded[1].victim), 0);
    assert_eq!(w.balance(&seeded[1].victim), expect.victim[1]);
    assert_eq!(w.cm.withdraw_payout(&w.treasury), expect.treasury);
    for (i, s) in seeded.iter().enumerate() {
        assert_eq!(w.cm.withdraw_payout(&s.challenger), expect.challenger[i]);
    }

    // Conservation: tokens moved only between parties, and what this contract
    // still holds is exactly the blocked victim's credit plus the bounty pool.
    assert_eq!(w.total(&seeded), before);
    assert_eq!(
        w.balance(&w.cm_id),
        w.cm.payout_of(&blocked) + w.cm.get_bounty_pool()
    );
}

/// A blocked treasury does not stop a fraud settlement either.
#[test]
fn test_a_treasury_that_cannot_receive_does_not_block_settlement() {
    let w = World::new(1_000, 100, 600, None);
    let seeded = w.seed(&[shortfall_claim(900)]);
    w.block(&w.treasury);

    w.settle();

    assert!(w.cm.is_settled(&1u64));
    assert!(w.cm.get_challenge(&seeded[0].id).verdict == Verdict::ChallengeWins);
}

// ---- An arbiter-gated claim nobody ruled on forfeits its bond ---------------

/// The arbiter never ruled: the claim fails, and its bond joins the bounty
/// pool exactly like any other failed claim's.
#[test]
fn test_an_unruled_claim_fails_and_forfeits_its_bond() {
    let w = World::new(0, 100, 600, None);
    let seeded = w.seed(&[unruled()]);

    w.settle();

    assert!(w.cm.get_challenge(&seeded[0].id).verdict == Verdict::ChallengeFails);
    assert_eq!(w.cm.get_bounty_pool(), STAKE);
    assert_eq!(w.cm.get_bonds_held(), 0);
    assert_eq!(w.owed(&seeded[0].challenger), 0);
    assert!(!w.cm.is_settled(&1u64));
    assert_eq!(w.freeze(), 0);
}

// ---- The arbiter cannot also be the treasury --------------------------------

#[test]
#[should_panic(expected = "arbiter_is_treasury")]
fn test_constructor_refuses_an_arbiter_that_is_the_treasury() {
    let env = Env::default();
    env.mock_all_auths();
    let same = Address::generate(&env);
    env.register(
        ChallengeManager,
        ChallengeManagerArgs::__constructor(
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &Address::generate(&env),
            &same,
            &same,
            &STAKE,
            &Address::generate(&env),
            &None,
        ),
    );
}

// ---- Only the claim that OPENED a window forfeits for going unruled ---------

/// File an arbiter-gated claim through `challenge()` at `at`, joining the
/// window if one is open. Returns (id, challenger).
fn file_fake_signature(w: &World, at: u64) -> (u64, Address) {
    let challenger = Address::generate(&w.env);
    BlockTokenClient::new(&w.env, &w.token).mint(&challenger, &STAKE);
    w.env.ledger().set_timestamp(at);
    let id = w.cm.challenge(
        &challenger,
        &1u64,
        &ProofType::FakeSignature,
        &Address::generate(&w.env),
        &STAKE,
    );
    (id, challenger)
}

/// An honest arbiter-gated claim that joins someone else's window one second
/// before it closes gives the arbiter no time to rule. It added no lock time,
/// so it is not the griefing the forfeit exists for: it settles as
/// `Unadjudicated` and its bond is credited back in full, with no share of
/// anything.
#[test]
fn test_an_unruled_claim_that_joined_a_window_gets_its_bond_back() {
    let w = World::new(0, 100, 600, None);
    let seeded = w.seed(&[upheld(50)]);
    let (joiner, joiner_addr) = file_fake_signature(&w, CLAIM_WINDOW_SECONDS - 1);
    assert_eq!(w.cm.get_window(&1u64).unwrap().claims.len(), 2);

    w.settle();

    assert!(w.cm.get_challenge(&joiner).verdict == Verdict::Unadjudicated);
    assert_eq!(w.cm.payout_of(&joiner_addr), STAKE);
    assert!(w.cm.get_challenge(&seeded[0].id).verdict == Verdict::ChallengeWins);
    assert_eq!(w.cm.get_bounty_pool(), 0);
}

/// Both in one window: the unruled claim that opened it forfeits, the unruled
/// claim that joined it does not, and the hygiene bounty is paid from the
/// opener's forfeited bond (and a ruled-false claim's) but never from the
/// joiner's.
#[test]
fn test_opener_forfeits_and_joiner_does_not_in_one_window() {
    let w = World::new(0, 100, 600, None);
    let seeded = w.seed(&[unruled(), ruled_false(), upheld(0)]);
    let (joiner, joiner_addr) = file_fake_signature(&w, CLAIM_WINDOW_SECONDS - 1);

    w.settle();

    assert!(w.cm.get_challenge(&seeded[0].id).verdict == Verdict::ChallengeFails);
    assert!(w.cm.get_challenge(&seeded[1].id).verdict == Verdict::ChallengeFails);
    assert!(w.cm.get_challenge(&seeded[2].id).verdict == Verdict::ChallengeWins);
    assert!(w.cm.get_challenge(&joiner).verdict == Verdict::Unadjudicated);
    // The hygiene bounty: the two forfeited bonds, all to the one admitted
    // claim, on top of its own bond.
    assert_eq!(w.cm.payout_of(&seeded[2].challenger), STAKE + 2 * STAKE);
    assert_eq!(w.cm.payout_of(&seeded[0].challenger), 0);
    assert_eq!(w.cm.payout_of(&joiner_addr), STAKE);
    assert_eq!(w.cm.get_bounty_pool(), 0);
    assert_eq!(w.cm.get_bonds_held(), 0);
    assert_eq!(w.balance(&w.cm_id), 3 * STAKE + STAKE);
}

// ---- Interleaved settlements price their bounties from exact counters ------

fn hygiene_pair() -> StdVec<Spec> {
    std::vec![ruled_false(), upheld(0)]
}

/// Two certificates' hygiene windows, each funding its own bounty from its own
/// forfeited bond. Settling them interleaved — A's price between B's scan and
/// B's price, and so on — gives exactly the bounties and credits of settling A
/// fully and then B.
#[test]
fn test_interleaved_settlements_price_the_same_bounties() {
    let sequential = World::new(0, 1_000, 1_000, None);
    let sa = sequential.seed_on(1, &hygiene_pair());
    let sb = sequential.seed_on(2, &hygiene_pair());
    sequential.env.ledger().set_timestamp(CLAIM_WINDOW_SECONDS);
    for _ in 0..4 {
        sequential.cm.close_window(&1u64);
    }
    for _ in 0..4 {
        sequential.cm.close_window(&2u64);
    }

    let interleaved = World::new(0, 1_000, 1_000, None);
    let ia = interleaved.seed_on(1, &hygiene_pair());
    let ib = interleaved.seed_on(2, &hygiene_pair());
    interleaved.env.ledger().set_timestamp(CLAIM_WINDOW_SECONDS);
    for _ in 0..4 {
        interleaved.cm.close_window(&1u64);
        interleaved.cm.close_window(&2u64);
    }

    for (seq, int) in [(&sa, &ia), (&sb, &ib)] {
        for (a, b) in seq.iter().zip(int.iter()) {
            assert_eq!(
                sequential.cm.payout_of(&a.challenger),
                interleaved.cm.payout_of(&b.challenger)
            );
        }
    }
    // Each window's admitted claim gets its own bond and the other claim's
    // forfeited bond as bounty.
    assert_eq!(interleaved.cm.payout_of(&ib[1].challenger), 2 * STAKE);
    assert_eq!(interleaved.cm.payout_of(&ia[1].challenger), 2 * STAKE);
    assert_eq!(interleaved.cm.get_bonds_held(), 0);
    assert_eq!(interleaved.cm.get_bounty_pool(), 0);
}
