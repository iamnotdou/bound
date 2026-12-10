#![no_std]
// `initialize` takes 9 arguments (`env` plus eight), two over clippy's default
// threshold of 7. The argument list of a `pub fn` in a #[contractimpl] block is
// the contract's on-chain ABI: changing it would change the generated bindings
// and force a redeploy to a new address. The lint has to be silenced at crate
// level rather than on the impl block, because #[contractimpl] re-emits the
// signature as sibling items that an item-level allow does not cover.
#![allow(clippy::too_many_arguments)]
// USDC amounts are written as <dollars>_<7 decimals>, e.g. 10_0000000 is $10.
// Clippy reads that as inconsistent grouping; the grouping is deliberate so the
// dollar figure stays legible.
#![allow(clippy::inconsistent_digit_grouping)]
use soroban_sdk::{
    contract, contractimpl, contracttype, token, Address, Env, IntoVal, Symbol, Vec, I256,
};

#[contracttype]
#[derive(Clone, PartialEq)]
pub enum ProofType {
    // Kategori A — kontrat kendisi doğrular (trustless).
    //
    // `InsufficientReserve` settles through the full waterfall: its harm is the
    // shortfall, an amount the operator actually failed to commit.
    //
    // `BoundExceeded` and `ExpiredCertificate` are also trustless — the router
    // is the source of truth for both — but on their own they settle in
    // HYGIENE MODE, unless the arbiter states a harm for them (see
    // `resolve_by_arbiter`). See `price_hygiene` for why that is not a
    // shortcut.
    InsufficientReserve,
    BoundExceeded,
    ExpiredCertificate,
    // Kategori B — arbiter verdict verir (on-chain kanıtlanamaz).
    FakeSignature,
}

#[contracttype]
#[derive(Clone, PartialEq)]
pub enum Verdict {
    Pending,
    /// Proven at filing (or upheld by the arbiter), still true at window
    /// close: admitted to settlement.
    ChallengeWins,
    /// Wrong at filing, ruled false by the arbiter, or an arbiter-gated claim
    /// that opened the window and was never ruled on. The bond is forfeited —
    /// this is the only outcome that forfeits one.
    ChallengeFails,
    /// DESIGN-V2 §2. Right at filing, remedied by the operator before the
    /// window was settled. The bond is credited back **in full** and, unless another
    /// claim in the window is admitted, the certificate survives and nobody is
    /// slashed.
    Cured,
    /// An unruled arbiter-gated claim (`FakeSignature`) that JOINED a window
    /// someone else opened. Its bond is credited back in full and it shares in
    /// nothing: it added no lock time, and may have joined too late for the
    /// arbiter to rule. An unruled claim that OPENED the window settles as
    /// `ChallengeFails` instead (see `classify`).
    Unadjudicated,
}

#[contracttype]
#[derive(Clone)]
pub struct Challenge {
    pub challenger: Address,
    pub cert_id: u64,
    pub proof_type: ProofType,
    pub victim: Address,
    pub stake: i128,
    pub verdict: Verdict,
    /// Ledger time the claim was filed. DESIGN-V2 §2: the predicate is
    /// evaluated here, and this is the instant the recorded state belongs to.
    pub filed_at: u64,
    /// DESIGN-V2 §2. The predicate's value **at filing** (for `FakeSignature`,
    /// the arbiter's verdict), recorded once and never recomputed. What was
    /// true when the challenge was filed stays true, so an operator cannot flip
    /// it to false and pocket the bond.
    pub proven: bool,
    /// The harm the predicate quantified **at filing**, in stroops, or the
    /// figure the arbiter stated in its place. The settlement weights are
    /// derived from it (see `weight`); live state never resizes it.
    pub harm: i128,
    /// False only for a `FakeSignature` claim the arbiter has not ruled on yet.
    /// Every on-chain predicate adjudicates itself at filing.
    pub adjudicated: bool,
    /// True when `harm` was **stated by the arbiter** rather than computed by a
    /// predicate. The distinction decides how the number aggregates across a
    /// claim window — see `weight`.
    pub arbitrated: bool,
}

/// DESIGN-V2 §1. The claim window opened by the first challenge against a
/// certificate that is not rejected at filing.
///
/// A window is a *certificate-level* object, not a challenge-level one. That is
/// the whole point: settlement runs once, over every claim the window admitted,
/// so being first is worth nothing.
#[contracttype]
#[derive(Clone)]
pub struct ClaimWindow {
    pub cert_id: u64,
    pub opened_at: u64,
    pub closes_at: u64,
    /// Every claim filed against this certificate while the window was open,
    /// in filing order. The order is recorded for auditability only — no payout
    /// anywhere below reads it.
    pub claims: Vec<u64>,
}

// Storage lifetime — defect L2. Soroban archives instance and persistent
// entries whose TTL lapses, and reaching an archived entry aborts the
// transaction rather than returning a default. Nothing here extended any TTL.
// 17,280 ledgers is one day at the ~5s close; the full reasoning for 120 days
// of runway, a threshold at half of it, and who pays the rent lives on the same
// two constants in `contracts/registry/src/lib.rs`.
const LEDGERS_PER_DAY: u32 = 17_280;
pub const TTL_THRESHOLD: u32 = 60 * LEDGERS_PER_DAY;
pub const TTL_EXTEND_TO: u32 = 120 * LEDGERS_PER_DAY;

#[contracttype]
pub enum DataKey {
    Registry,
    AuditorStaking,
    ReserveVault,
    FeeEscrow,
    Token,
    Arbiter,
    /// The PaymentRouter, source of truth for `spent` and `post_expiry_spent`.
    /// Set once, after initialize — see `set_router`.
    Router,
    /// The PremiumVault, source of the step-4 premium forfeiture. Set once,
    /// after initialize — see `set_premium_vault`.
    PremiumVault,
    /// Where unassigned money goes: the slash beyond the assessed victims'
    /// unpaid harm, the predicate group's share of every victim pot, and every
    /// rounding remainder. Never a challenger.
    Treasury,
    MinStake,
    Challenge(u64),
    ChallengeCount,
    /// Sum of challenger bonds currently held and still owed back. Anything the
    /// contract holds above this is forfeited-bond surplus, which is what funds
    /// the hygiene bounty.
    BondsHeld,
    /// DESIGN-V2 §1. The open claim window for a certificate, if any. Keyed by
    /// `cert_id`, not by challenge id.
    Window(u64),
    /// Set once a certificate's window has closed with at least one admitted
    /// claim. The certificate is dead, its allocation retired and (unless it
    /// settled in hygiene mode) its reserve drawn on, so no second window may
    /// ever open on it.
    Settled(u64),
    /// The progress of a settlement that has started but not finished, keyed
    /// by `cert_id`. Present from the first `close_window` /
    /// `close_window_early` step until the last; see `settle_step`.
    Settling(u64),
    /// Money this contract holds for settlement payouts: pots a settlement
    /// has taken delivery of but not yet credited (the reserve draw and fee,
    /// the slash, the forfeited premium, reserved hygiene bounty shares) plus
    /// every `Payout` credit not yet withdrawn. Not bounty-pool money, so
    /// `bounty_pool` subtracts it.
    PayoutsHeld,
    /// What an address may withdraw (`withdraw_payout`): every amount a
    /// settlement owes it — returned bonds, fees, bounties, victim shares, and
    /// for the treasury everything no claim was owed. Credited, never pushed,
    /// so no recipient can make a settlement fail by being unable to receive.
    Payout(Address),
}

/// The progress of a batched settlement (`DataKey::Settling`). Internal: no
/// entry point takes or returns it.
#[contracttype(export = false)]
#[derive(Clone)]
pub struct Settlement {
    /// Started by `close_window_early`: every claim must be already-wrong.
    pub early: bool,
    /// Which step comes next: `PHASE_SCAN`, `PHASE_PRICE`, `PHASE_PAY` or
    /// `PHASE_FINISH`.
    pub phase: u32,
    /// The next index into the window's `claims` for the current pass.
    pub cursor: u32,
    /// The live predicates, each read once (see `live_predicate`).
    pub live_reserve: Option<bool>,
    pub live_bound: Option<bool>,
    pub live_expired: Option<bool>,
    // Accumulated by pass 1.
    pub admitted: u32,
    pub rejected_stake: i128,
    pub arbitrated_harm: i128,
    pub shortfall: i128,
    pub shortfall_claims: i128,
    // The pots, sized once by the price step.
    pub total_harm: i128,
    pub reserve_draw: i128,
    pub victim_pool: i128,
    pub fee_pool: i128,
    pub slash: i128,
    pub slash_to_victims: i128,
    pub premium_received: i128,
    pub bounty_share: i128,
    // Credited so far by pass 2, so `finish` can credit each remainder on.
    pub victim_paid: i128,
    pub fee_paid: i128,
    pub slash_victims_paid: i128,
    pub premium_paid: i128,
}

impl Settlement {
    fn start(early: bool) -> Self {
        Settlement {
            early,
            phase: PHASE_SCAN,
            cursor: 0,
            live_reserve: None,
            live_bound: None,
            live_expired: None,
            admitted: 0,
            rejected_stake: 0,
            arbitrated_harm: 0,
            shortfall: 0,
            shortfall_claims: 0,
            total_harm: 0,
            reserve_draw: 0,
            victim_pool: 0,
            fee_pool: 0,
            slash: 0,
            slash_to_victims: 0,
            premium_received: 0,
            bounty_share: 0,
            victim_paid: 0,
            fee_paid: 0,
            slash_victims_paid: 0,
            premium_paid: 0,
        }
    }
}

/// The four kinds of settlement step, in order. A call runs exactly one.
const PHASE_SCAN: u32 = 0;
const PHASE_PRICE: u32 = 1;
const PHASE_PAY: u32 = 2;
const PHASE_FINISH: u32 = 3;

/// Claim visits one scanning or paying call may make. `price` and `finish`
/// are calls of their own and visit no claim, so a window of `n` claims takes
/// `2 * ceil(n / SETTLE_STEP_CLAIMS) + 2` calls: scan, price, pay, finish.
/// A one-claim window takes four.
///
/// THE BUDGET. Soroban caps each transaction's footprint and work. Assumed
/// here: 40 ledger entries read (every footprint entry counts, contract
/// instances and wasm code included), 25 written, 100M instructions — the
/// launch-era (Protocol 20) mainnet values. Those are network configuration,
/// not constants of this contract; the live values may be higher, and a full
/// step of each kind should be measured on testnet by simulation before this
/// number is raised. Lowering it only costs more calls.
///
/// Entries per call, worst case, counted from the code of every contract
/// each step calls (fixed = this contract's instance, its wasm, `Window`,
/// `Settling`; "bal X" = the token balance entry, a trustline or contract
/// data, of X; "credit X" = `Payout(X)`):
///
/// | step | reads | writes |
/// |---|---|---|
/// | scan, `k` visits | fixed 4 + `k` (`Challenge`) + ≤ 11 live readings, each once per settlement (registry instance, wasm, `Certificate`, `AgentCert`; vault instance, wasm, `Balance`; router instance, wasm, `Spent`, `PostExpiry`) | 2 |
/// | price, fraud, premium vault set | 22: fixed 4 + vault instance, wasm, `Balance` + token instance, bal vault, bal staking, bal this + staking instance, wasm, `Allocation`, `AllocationAuditor`, `Allocated`, `Stake` + premium vault instance, wasm, `Coverage`, bal premium vault, bal its treasury | 12 |
/// | price, hygiene | 6: fixed 4 + token instance, bal this | 2 |
/// | pay, `k` visits, each claim with its own challenger and victim | fixed 4 + 3`k`: per claim `Challenge`, credit challenger, credit victim — no cross-contract call at all | 2 + 3`k` (this instance, `Settling`) |
/// | finish, fraud | 18: fixed 4 + `Settled` + credit treasury + staking instance, wasm, `Allocation`, `AllocationAuditor`, `AllocationUnlockAt`, `Allocated`, `Stake` + registry instance, wasm, `Certificate`, `AgentCert`, `ClaimFreeze` | 11 |
/// | finish, hygiene, premium vault set | 23: as fraud without the credit, plus premium vault instance, wasm, `Coverage`, token instance, bal premium vault, bal its treasury | 14 |
/// | finish, nothing admitted | 8: fixed 4 + registry instance, wasm, `Certificate`, `ClaimFreeze` | 4 |
/// | `withdraw_payout` (not a step) | 6: this instance, wasm, credit, token instance, bal this, bal recipient | 4 |
///
/// The paying call binds: `2 + 3k ≤ 25` gives `k ≤ 7` (and `4 + 3k ≤ 40`
/// gives `k ≤ 12`). At 7 a paying call reads 25 entries and writes 23, a
/// scanning call reads at most 22, and `price` and `finish` fit with room to
/// spare. Since payouts are credits, a paying visit makes no cross-contract
/// call, so its instruction cost is this contract's own storage work; the
/// scan's first live readings and `price`/`finish` make the wasm calls, a
/// bounded handful each. All of it is an estimate to be measured on testnet.
///
/// Before `price` and `finish` were steps of their own they rode on the call
/// that ended a pass, adding their entries to a full batch of visits, which
/// no batch size made safe.
const SETTLE_STEP_CLAIMS: u32 = 7;

/// The challenger's fee, in basis points of **proven harm**.
///
/// Deliberately a share of harm and not of the auditor's stake. v1 paid 20% of
/// the live stake, which made hunting *auditors* profitable rather than hunting
/// *fraud*: the payout scaled with how much collateral the auditor happened to
/// have, not with what anyone lost. Anchoring it to harm means a challenge is
/// worth filing in proportion to the damage it surfaces — up to what the
/// reserve still holds after the victim draw, which is the only place the fee
/// is paid from (see `price_fraud`, step 2).
const CHALLENGER_FEE_BPS: i128 = 1_000; // 10%

/// Flat bounty for a proof that is true but that nobody can evidence harm for
/// (see `price_hygiene`). Fixed, small, and never scaled by the auditor's
/// stake — its job is to pay for the gas of killing a dead certificate, not to
/// fund a hunting expedition.
const HYGIENE_BOUNTY: i128 = 10_0000000; // $10

/// DESIGN-V2 §1. How long a claim window stays open, in ledger seconds.
///
/// The first challenge against a certificate that is not rejected at filing
/// opens a window instead of settling. Any party may file an additional claim against the same
/// certificate until it closes, and settlement then runs **once**, over all
/// admitted claims, paying pro rata when proven harm exceeds the collateral.
///
/// WHY THIS EXISTS. Settlement invalidates the certificate, drains the reserve
/// and retires the allocation, so under the old lifecycle the *first* settled
/// challenge foreclosed every honest claim behind it. A self-challenge for the
/// minimum bond, filed and resolved immediately, permanently destroyed the
/// coverage other victims were relying on. The waterfall already ensured the
/// attacker gained nothing by it — and the honest victims still lost
/// everything, which is just as fatal.
///
/// THE COST, STATED HONESTLY. A genuine victim now waits out the whole window
/// before being paid a stroop, even when theirs is the only claim ever filed.
/// That latency is real and it is the price of not letting a self-dealer
/// foreclose them. It belongs in the trust model as a known latency, not
/// hidden. 72 hours is DESIGN-V2 §1's proposal, not a researched number.
const CLAIM_WINDOW_SECONDS: u64 = 72 * 60 * 60;

/// The freeze written for a window backed by a proven or upheld claim: "until
/// this window is settled". The Registry has no such state, so it is spelled as
/// the largest timestamp there is, which no ledger reaches; the last step of
/// every settlement (`finish`, reached from `close_window` and
/// `close_window_early`) writes the freeze back to 0.
///
/// It cannot be held forever by inaction: `close_window` is permissionless from
/// `closes_at` on, so any claimant, the operator or the auditor can end it.
/// What would hold it is a settlement that cannot run. Overflow is ruled out
/// by `MAX_HARM`, which bounds every harm entering a window so the
/// overflow-checked waterfall cannot panic on arithmetic. A window with more
/// claims than one transaction can read is ruled out by settling in bounded
/// steps (`SETTLE_STEP_CLAIMS` claim visits per call, see `settle_step`):
/// however many claims a window holds, enough calls settle it. While it
/// stands, the Registry's settlement deadline is `u64::MAX`
/// too; nothing in this contract adds to that deadline, so it never overflows
/// here.
const FROZEN_UNTIL_SETTLED: u64 = u64::MAX;

/// DESIGN-V2 §7. How long after `expires_at` a payment is still treated as
/// ordinary business rather than evidence of an expired covenant.
///
/// Without it, one $1 payment a second after expiry — which a hostile
/// counterparty can induce by simply invoicing the agent — permanently kills an
/// honest certificate. The window is free post-expiry coverage a hostile
/// operator can plan around, which is a real cost; it is accepted because the
/// alternative is a cliff anybody can push an honest operator off for a dollar.
/// 24 hours is §7's proposal, not a researched number.
const GRACE_WINDOW_SECONDS: u64 = 24 * 60 * 60;

/// DESIGN-V2 §7. The de-minimis floor, in basis points **of the certificate's
/// own bound**: 0.1%.
///
/// A percentage rather than a flat amount, because a flat floor is irrelevant at
/// a $1M bound and fatal at a $1k one. Anchoring it to the bound means the band
/// of unprovable late payments it creates is bounded by the same number the
/// certificate already advertises to its counterparties.
const DE_MINIMIS_FLOOR_BPS: i128 = 10;

/// The largest harm any claim may carry into a settlement: 10^24 stroops, i.e.
/// 10^17 USDC at 7 decimals — some five orders of magnitude above world GDP.
///
/// WHY A CEILING. A window backed by a proven or upheld claim stays frozen
/// until it is settled (`FROZEN_UNTIL_SETTLED`), and the settlement uses
/// overflow-checked arithmetic. A harm large enough to overflow it would make
/// every `close_window` panic and freeze the certificate for good, so the
/// number is bounded where it enters: `resolve_by_arbiter` refuses anything
/// above it (`harm_too_large`), and `insufficient_reserve_harm` clamps the
/// predicate's shortfall to it. No other harm exists: the two hygiene
/// predicates record zero.
///
/// THE DERIVATION. Let `H` = this constant and `N` the number of claims in one
/// window. Nothing caps `N` except its type — the claim list and every loop
/// over it index with `u32` — so `N < 2^32` is the only bound used here.
///
/// * Every weight is at most `H` (an arbiter harm, or a share of one clamped
///   shortfall), so `total_harm`, `arbitrated_harm` and every pot sized from
///   them (`victim_pool`, `victim_cap`, the forfeited premium received) are at
///   most `N * H < 2^32 * 10^24 ≈ 4.3e33`.
/// * The fee is `total_harm * CHALLENGER_FEE_BPS`, at most `4.3e36` — about
///   40 times below `i128::MAX ≈ 1.7e38`. This is the binding term.
/// * `share`'s `pool * weight` could reach `N * H * H ≈ 4.3e57`, which no
///   useful `H` keeps inside an `i128`, so that one product is formed in
///   `I256` (at most `2^255`); its quotient is at most `pool` and fits back.
/// * `reserve + allocation` are token amounts, not harms, and are summed with
///   `saturating_add`, which leaves `min(total_harm, ..)` unchanged.
pub const MAX_HARM: i128 = 1_000_000_000_000_000_000_000_000;

/// A structural mirror of `payment_router::PostExpiry`.
///
/// The ChallengeManager reads the router over `invoke_contract`, so it needs the
/// return type locally. A `#[contracttype]` struct is encoded as a map keyed by
/// field **name**, so this decodes the router's value as long as the names and
/// types match. It is duplicated rather than imported to keep the router out of
/// this crate's dependency graph — the contracts are deployed and upgraded
/// independently, and a compile-time dependency would not make the on-chain ABI
/// any more coupled than it already is. If you change `PostExpiry` in the
/// router, change it here; `expired_certificate_upholds_when_all_three_conditions_hold`
/// in the integration harness fails loudly if the two drift.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct PostExpiry {
    pub total: i128,
    pub count: u32,
    pub max_payment: i128,
    pub max_payment_at: u64,
    pub first_at: u64,
}

#[contract]
pub struct ChallengeManager;

#[contractimpl]
impl ChallengeManager {
    pub fn initialize(
        env: Env,
        registry: Address,
        auditor_staking: Address,
        reserve_vault: Address,
        fee_escrow: Address,
        token: Address,
        arbiter: Address,
        treasury: Address,
        min_stake: i128,
    ) {
        if env.storage().instance().has(&DataKey::Registry) {
            panic!("already_initialized");
        }
        // The arbiter names the victims, and a named victim can receive the
        // auditor's slash (step 3) as well as the reserve and the premium. The
        // treasury receives whatever no victim is owed. One party holding both
        // roles would decide, through the victims it names, how the auditor's
        // money divides between its two pockets — so the two must be distinct
        // parties. This contract can only check that they are distinct
        // addresses; that the operator is neither is enforced at deploy.
        if arbiter == treasury {
            panic!("arbiter_is_treasury");
        }
        env.storage().instance().set(&DataKey::Registry, &registry);
        env.storage()
            .instance()
            .set(&DataKey::AuditorStaking, &auditor_staking);
        env.storage()
            .instance()
            .set(&DataKey::ReserveVault, &reserve_vault);
        env.storage()
            .instance()
            .set(&DataKey::FeeEscrow, &fee_escrow);
        env.storage().instance().set(&DataKey::Token, &token);
        env.storage().instance().set(&DataKey::Arbiter, &arbiter);
        // Named once, at initialize. No admin and no upgrade path: making the
        // treasury mutable would reopen the prize this whole waterfall exists to
        // remove.
        env.storage().instance().set(&DataKey::Treasury, &treasury);
        env.storage().instance().set(&DataKey::MinStake, &min_stake);
        env.storage().instance().set(&DataKey::BondsHeld, &0i128);
        env.storage()
            .instance()
            .set(&DataKey::ChallengeCount, &0u64);
        Self::bump_instance(&env);
    }

    /// Point this contract at the PaymentRouter.
    ///
    /// Separate from `initialize` for one reason: the argument list of a
    /// `pub fn` in a `#[contractimpl]` block is the contract's ABI, and
    /// `initialize` already has eight parameters that the deploy script and the
    /// committed bindings pass positionally. A ninth would break both at
    /// runtime for no gain, so the wiring is a second one-shot call instead.
    ///
    /// **Arbiter-authorized, and settable exactly once.** `initialize` is
    /// unauthenticated (a known defect, tested as such), and copying that here
    /// would be materially worse: whoever wins the race to name the router names
    /// the contract that reports `spent`, and a lying router can invalidate any
    /// certificate it likes. The arbiter is already a named trusted party at
    /// `initialize`, so requiring their signature grants no new trust and closes
    /// the race. There is no re-pointing, for the same reason the treasury
    /// cannot be re-pointed.
    pub fn set_router(env: Env, router: Address) {
        let arbiter: Address = env.storage().instance().get(&DataKey::Arbiter).unwrap();
        arbiter.require_auth();
        if env.storage().instance().has(&DataKey::Router) {
            panic!("router_already_set");
        }
        env.storage().instance().set(&DataKey::Router, &router);
        Self::bump_instance(&env);
    }

    pub fn get_router(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::Router)
            .expect("router_not_set")
    }

    /// Point this contract at the PremiumVault, which owns step 4 of the
    /// settlement waterfall.
    ///
    /// A second one-shot call rather than a tenth `initialize` argument, for
    /// exactly the reasons spelled out on `set_router`: `initialize`'s argument
    /// list is the on-chain ABI, the deploy script and the committed bindings
    /// pass it positionally, and widening it would break both at runtime.
    ///
    /// **Arbiter-authorized, and settable exactly once.** The vault named here
    /// is handed the certificate's forfeited premium and told where to send it,
    /// so whoever names it can name a contract that keeps the money. The arbiter
    /// is already a trusted party at `initialize`, so requiring their signature
    /// grants no new trust and closes the race. There is no re-pointing, for the
    /// same reason the treasury cannot be re-pointed.
    pub fn set_premium_vault(env: Env, premium_vault: Address) {
        let arbiter: Address = env.storage().instance().get(&DataKey::Arbiter).unwrap();
        arbiter.require_auth();
        if env.storage().instance().has(&DataKey::PremiumVault) {
            panic!("premium_vault_already_set");
        }
        env.storage()
            .instance()
            .set(&DataKey::PremiumVault, &premium_vault);
        Self::bump_instance(&env);
    }

    pub fn get_premium_vault(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::PremiumVault)
            .expect("premium_vault_not_set")
    }

    /// The vault every reserve proof and every settlement payment reads.
    ///
    /// Exposed for the Registry, which needs it at `attest` (DESIGN-V2 §4) to
    /// check a certificate's reserve is funded *against the same contract this
    /// one will later measure the shortfall on*. Publishing the address rather
    /// than letting the Registry hold its own copy is what makes the two
    /// checks agree by construction instead of by convention: there is exactly
    /// one `DataKey::ReserveVault` in the deployment, and it is this one.
    pub fn get_reserve_vault(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::ReserveVault)
            .expect("reserve_vault_not_set")
    }

    /// Whether step 4 is live. False means a deployment that never called
    /// `set_premium_vault`, in which case settlement silently skips the premium
    /// step — see `premium_vault`.
    pub fn has_premium_vault(env: Env) -> bool {
        env.storage().instance().has(&DataKey::PremiumVault)
    }

    /// File a claim against a certificate. Anyone may; a bond keeps it honest.
    ///
    /// DESIGN-V2 §1 + §2. This call does three things that the pre-window
    /// lifecycle did not:
    ///
    /// 1. **It evaluates the predicate now, and records the answer.** Nothing
    ///    downstream ever recomputes whether the challenger was right — only
    ///    whether the operator has since fixed it. An operator who tops the
    ///    reserve back up during the window can no longer flip the predicate to
    ///    false and pocket the bond.
    /// 2. **A claim that is true at filing opens or joins a claim window**
    ///    rather than settling. The first one freezes the certificate; the rest
    ///    queue up behind it and are all paid together, pro rata, at close.
    /// 3. **A claim that is false at filing, with no window open, is rejected
    ///    on the spot** and its bond forfeited. It deliberately does not open a
    ///    window: if a wrong claim could freeze a certificate for 72 hours,
    ///    anybody could freeze any certificate for the price of the minimum
    ///    bond. Once a window *is* open a wrong claim is allowed to join it —
    ///    it changes nothing, it is rejected at close, and that is exactly what
    ///    §2 asks for when a claim is filed after a cure.
    ///
    /// `victim` is only the challenger's suggestion of who should be
    /// compensated. It is stored unchecked and never paid as such: a claim
    /// settled on its predicate alone pays no victim (R2, in `price_fraud`),
    /// and a claim the arbiter upholds has its victim replaced by the address
    /// the arbiter names in `resolve_by_arbiter`.
    pub fn challenge(
        env: Env,
        challenger: Address,
        cert_id: u64,
        proof_type: ProofType,
        victim: Address,
        stake: i128,
    ) -> u64 {
        challenger.require_auth();

        let min_stake: i128 = env.storage().instance().get(&DataKey::MinStake).unwrap();
        if stake < min_stake {
            panic!("stake_below_minimum");
        }
        // A settled certificate is dead: reserve drawn on (outside hygiene
        // mode), allocation retired, status Invalid. A second window on it
        // could only manufacture a payout out of collateral that is no longer there.
        if env.storage().persistent().has(&DataKey::Settled(cert_id)) {
            panic!("certificate_already_settled");
        }
        // A settlement under way has already read the claim list; a claim
        // joining now would be missed by it. Only reachable during an early
        // close: a natural close starts after `closes_at`, which the window
        // check below refuses anyway.
        if env.storage().persistent().has(&DataKey::Settling(cert_id)) {
            panic!("settlement_in_progress");
        }

        let now = env.ledger().timestamp();
        let open_window: Option<ClaimWindow> =
            env.storage().persistent().get(&DataKey::Window(cert_id));
        // A window past its close is not a window: it has to be closed and
        // settled before anything else happens to this certificate. Refusing
        // here rather than silently opening a second window is what keeps
        // "settlement runs once, over all admitted claims" true.
        if let Some(w) = &open_window {
            if now >= w.closes_at {
                panic!("claim_window_closed");
            }
        }

        // ---- R1. Nothing may be proven against a certificate whose collateral
        // the protocol has already released ---------------------------------
        //
        // The Registry's `get_cert_settlement_deadline` means two things: the
        // instant from which nothing more can be proven against this
        // certificate, and therefore the instant its collateral may unwind.
        // Both money contracts honour the second half and release no earlier
        // than this instant (each takes the later of it and its own snapshot).
        // Nothing honoured the first half, and
        // the gap was a High finding:
        //
        //   `reserve_shortfall` compares the certificate's IMMUTABLE claimed
        //   reserve against the vault's LIVE balance, and `release_to_operator`
        //   zeroes that balance at the deadline. So the moment the protocol
        //   itself invites the operator to reclaim their money, every
        //   honestly-completed certificate acquires a permanently true
        //   `InsufficientReserve` proof. Filing it costs gas, re-freezes the
        //   certificate — which traps the auditor's allocation, because
        //   `release_allocation` is a separate call the auditor has to make
        //   themselves — and 72 hours later sends the entire allocation to the
        //   treasury. Nothing went wrong on that certificate and nobody is
        //   compensated: it is free, total destruction of auditor capital.
        //
        // The rail is the deadline itself. A claim filed after it is settling
        // against a pot the protocol already promised away, so it is refused.
        //
        // WHY ALL PROOF TYPES AND NOT JUST `InsufficientReserve`. The deadline's
        // stated meaning is not proof-type-specific, and neither is the harm: a
        // `FakeSignature` or hygiene claim filed after it lands on exactly the
        // same already-released collateral (an upheld `FakeSignature` freezes
        // and slashes it; a proven hygiene claim freezes it and invalidates the
        // certificate). Special-casing one
        // predicate would leave the same free freeze available through the
        // others.
        //
        // AN ALREADY-OPEN WINDOW IS UNAFFECTED, and that is not an accident of
        // ordering: `get_cert_settlement_deadline` returns the LATER of
        // `expires_at + CHALLENGE_WINDOW_SECONDS` and the freeze this contract
        // wrote when a proven claim opened or joined the window, or when the
        // arbiter upheld one in it. That freeze is `FROZEN_UNTIL_SETTLED`
        // (`u64::MAX`), so while such a window is unsettled the deadline is
        // `u64::MAX`: joining claims pass this check until `closes_at` (where
        // `claim_window_closed` above stops them), and the window runs to
        // completion and settles exactly as it would have. Settlement writes
        // the freeze back to 0, so afterwards the deadline is the plain
        // `expires_at + CHALLENGE_WINDOW_SECONDS` again. (A window holding no proven or upheld claim
        // — e.g. only an unruled arbiter-gated one — carries no freeze — see
        // R3 below — so past `expires_at + CHALLENGE_WINDOW_SECONDS` it admits
        // no further claims.)
        //
        // THE COST, STATED PLAINLY. A genuine breach discovered after the
        // deadline is now unchallengeable. That is accepted because bounding
        // precisely this is what the deadline is for — the alternative is
        // collateral that can never safely unwind — and because the alternative
        // reading leaves every honest certificate permanently attackable. It is
        // recorded in DESIGN-V2 §10.
        if now >= Self::cert_settlement_deadline(&env, cert_id) {
            panic!("settlement_deadline_passed");
        }

        // Bond moves into the ChallengeManager and stays at risk until the
        // window closes.
        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &challenger,
            &env.current_contract_address(),
            &stake,
        );

        let count: u64 = env
            .storage()
            .instance()
            .get(&DataKey::ChallengeCount)
            .unwrap();
        let challenge_id = count + 1;

        // ---- DESIGN-V2 §2, mechanism 1: evaluate at filing ----------------
        let (proven, harm, adjudicated) = match proof_type {
            ProofType::InsufficientReserve => {
                let short = Self::insufficient_reserve_harm(&env, cert_id);
                (short > 0, short, true)
            }
            // Both hygiene predicates: true or false is provable now, but the
            // number they produce is a counter and never a loss, so the harm
            // they record is zero. See the harm-aggregation comment above
            // `weight`.
            ProofType::BoundExceeded => (Self::verify_bound_exceeded(&env, cert_id), 0i128, true),
            ProofType::ExpiredCertificate => {
                (Self::verify_expired_certificate(&env, cert_id), 0i128, true)
            }
            // A forged auditor signature leaves no on-chain trace to read, so
            // there is nothing to evaluate at filing. It is recorded
            // un-adjudicated and waits for `resolve_by_arbiter`. If no ruling
            // comes before the window closes it forfeits its bond if it opened
            // the window, and gets it back if it joined one (see `classify`).
            ProofType::FakeSignature => (false, 0i128, false),
        };

        let ch = Challenge {
            challenger,
            cert_id,
            proof_type,
            victim,
            stake,
            verdict: Verdict::Pending,
            filed_at: now,
            proven,
            harm,
            adjudicated,
            arbitrated: false,
        };
        env.storage()
            .persistent()
            .set(&DataKey::Challenge(challenge_id), &ch);
        env.storage()
            .instance()
            .set(&DataKey::ChallengeCount, &challenge_id);
        env.storage()
            .instance()
            .set(&DataKey::BondsHeld, &(Self::bonds_held(&env) + stake));
        // The challenge record holds the bond liability. Archiving it would
        // abort every later resolve and strand the challenger's bond.
        Self::bump_instance(&env);
        Self::bump(&env, &DataKey::Challenge(challenge_id));

        // ---- R3. THE FREEZE IS HELD BY A PROVEN CLAIM, NOT BY THE WINDOW ---
        //
        // The finding: `FakeSignature` has no predicate, so it cannot be
        // rejected at filing the way a false `InsufficientReserve` claim is. It
        // opened a window and froze the certificate — no attestation, no reserve
        // withdrawal, no allocation release — and if the arbiter simply never
        // ruled, the close took the `Unadjudicated` branch and returned the bond
        // IN FULL. DESIGN-V2 §10 priced this griefing surface at "one minimum
        // bond for three days of frozen reserve and allocation"; the actual
        // price was gas plus 72 hours of float, repeatable in 72-hour blocks.
        // `close_window_early`, the mitigation §10 chose, needs the arbiter to
        // actually rule and is therefore unavailable in exactly the scenario
        // that defines the attack.
        //
        // THE FIX: an arbiter-gated claim does not freeze anything. A claim
        // still opens a window, still waits for the arbiter, and still settles
        // normally — it simply does not lock the operator's reserve or the
        // auditor's allocation while it does so.
        //
        // AND AN UNRULED ONE THAT OPENED THE WINDOW FORFEITS ITS BOND. The
        // window it opens still has to run its 72 hours, and once a proven
        // claim joins it the certificate is frozen until it settles; a
        // refunded bond made opening that window free. So an arbiter-gated
        // claim that opened the window and never got a ruling settles as
        // `ChallengeFails`, its bond into the bounty pool like any other failed
        // claim's (`classify`); the minimum bond is the price of the attempt.
        // One that JOINED an existing window added no lock time, and an honest
        // claimant joining near `closes_at` may leave the arbiter no time to
        // rule, so it settles as `Verdict::Unadjudicated` with its bond
        // credited back in full — "a claim nobody judged is not a claim the
        // challenger got wrong" still holds for it.
        //
        // THE FREEZE STILL ATTACHES THE MOMENT ANYTHING BACKS THE CLAIM: a
        // predicate that proved true at filing (below, in both branches, because
        // a proven claim may open a window OR join one an arbiter-gated claim
        // opened), or the arbiter upholding a `FakeSignature` claim
        // (`resolve_by_arbiter`). So the collateral is held whenever there is
        // something to hold it for, and only then.
        //
        // AND IT HOLDS UNTIL THE WINDOW IS SETTLED, not until `closes_at`. The
        // freeze is `FROZEN_UNTIL_SETTLED`, lifted only by the settlement's last
        // step (`finish`).
        // Ending it at `closes_at` left a gap before anyone called
        // `close_window` in which the operator could republish for the agent
        // (so an `ExpiredCertificate` claim read `Cured`) and the reserve and
        // allocation could unwind ahead of the settlement that was owed them.
        // The gap is not a trap: anyone may call `close_window` from
        // `closes_at` on.
        //
        // THE COST, STATED PLAINLY. An upheld `FakeSignature` finding can settle
        // against collateral that has already unwound. The exposure is bounded
        // and nameable rather than open-ended: the reserve and the allocation are
        // locked until the certificate's own settlement deadline whatever this
        // contract does, and R1 already refuses any filing from that deadline
        // onwards — so the loss requires the arbiter to still be silent at a
        // deadline the claim was necessarily filed before. That is a latency the
        // arbiter controls, on a party the protocol already trusts completely
        // with the verdict itself. Recorded in DESIGN-V2 §10.
        match open_window {
            Some(mut w) => {
                w.claims.push_back(challenge_id);
                env.storage()
                    .persistent()
                    .set(&DataKey::Window(cert_id), &w);
                Self::bump(&env, &DataKey::Window(cert_id));
                // A proven claim joining a window an arbiter-gated claim opened
                // has to freeze it now — the window itself did not. Re-freezing
                // an already-frozen certificate to the same
                // `FROZEN_UNTIL_SETTLED` is idempotent.
                if proven {
                    Self::freeze(&env, cert_id, FROZEN_UNTIL_SETTLED);
                }
            }
            None => {
                // Only a claim worth aggregating may open a window. An
                // adjudicated-false claim is settled immediately instead.
                if adjudicated && !proven {
                    Self::reject(&env, challenge_id);
                    return challenge_id;
                }
                let closes_at = now.saturating_add(CLAIM_WINDOW_SECONDS);
                let mut claims = Vec::new(&env);
                claims.push_back(challenge_id);
                env.storage().persistent().set(
                    &DataKey::Window(cert_id),
                    &ClaimWindow {
                        cert_id,
                        opened_at: now,
                        closes_at,
                        claims,
                    },
                );
                Self::bump(&env, &DataKey::Window(cert_id));
                // `proven` here means "a predicate evaluated it true at filing".
                // The only other claim that reaches this line is an
                // arbiter-gated one, which deliberately freezes nothing.
                if proven {
                    Self::freeze(&env, cert_id, FROZEN_UNTIL_SETTLED);
                }
            }
        }

        challenge_id
    }

    /// Arbiter adjudication: a verdict and a **quantity** on one live claim.
    /// This is an explicit trust assumption; the arbiter is named at
    /// `initialize`.
    ///
    /// It reaches any claim inside an open window, not just `FakeSignature`.
    /// That is what lets `BoundExceeded` and `ExpiredCertificate` — whose
    /// on-chain predicates are true but whose counters are never a loss — be
    /// given an assessed harm and settle through the full waterfall instead of
    /// hygiene mode.
    ///
    /// WHAT IT CANNOT REACH — **R4**, and this is DESIGN-V2 §2 working in both
    /// directions. On a claim carrying an on-chain predicate the arbiter may
    /// ADD to what the contract proved and may never CONTRADICT it: the verdict
    /// must match what the predicate recorded at filing, and the harm may not
    /// fall below the number it computed. The router and the vault are the
    /// source of truth for what they measure — no human may declare a breach
    /// they say did not happen, and none may deny one that did. The rule is
    /// enforced in the body, where the reasoning is written out in full.
    ///
    /// Only `FakeSignature` is fully the arbiter's to decide, which is the
    /// point: it is the proof type with nothing on-chain to read.
    ///
    /// **This no longer settles anything.** Under the claim window it records a
    /// verdict and a quantity on one claim; the money moves in `close_window`,
    /// together with every other claim in the window and pro rata against the
    /// same collateral. That is what stops an arbiter-gated claim from
    /// foreclosing the arithmetic ones filed beside it.
    ///
    /// The arbiter states the **quantity** as well as the verdict, and that
    /// `harm` feeds the same waterfall every other proof type uses.
    ///
    /// WHY THAT IS SAFE. The arbiter is already a fully trusted party for this
    /// proof type — they are the one deciding whether fraud occurred at all, so
    /// letting them also state the amount grants no new trust. And their number
    /// is bounded by exactly the same rails as an arithmetic one:
    /// `payable = min(total_harm, reserve + allocation)` caps the reserve draw
    /// plus the slash (the challenger fee, out of leftover reserve, and the
    /// forfeited premium come on top), victim compensation still comes only
    /// from the operator's own money for this certificate (its reserve and its
    /// forfeited premium), and the slash still goes only to the treasury. The
    /// auditor's stake therefore cannot be steered to anyone. The operator's
    /// money can, by design, to the address the arbiter names (below): an
    /// arbiter who upholds a claim and overstates its harm directs up to the
    /// reserve plus the accrued premium there. The rails bound how much, and
    /// the arbiter — not the challenger — decides to whom. Overstating harm
    /// also dilutes the honest claimants sharing the window, which is a real
    /// cost and is recorded as such in DESIGN-V2 §10.
    ///
    /// THE ARBITER NAMES THE VICTIM. The `victim` a challenger passes to
    /// `challenge` is only a suggestion: anyone can file, so it could be the
    /// challenger's own address. When the arbiter upholds a claim
    /// (`fraud_proven == true`) the stored `victim` is replaced by the
    /// `victim` given here, and every victim payout in `pay_claim` reads the
    /// stored value. On a re-ruling the latest upheld ruling's victim wins. On
    /// a rejection (`fraud_proven == false`) the argument is ignored and the
    /// stored victim is left as it was — it pays nothing unless a later ruling
    /// upholds the claim, which names a victim again.
    pub fn resolve_by_arbiter(
        env: Env,
        challenge_id: u64,
        fraud_proven: bool,
        harm: i128,
        victim: Address,
    ) {
        let arbiter: Address = env.storage().instance().get(&DataKey::Arbiter).unwrap();
        arbiter.require_auth();

        if harm < 0 {
            panic!("invalid_harm");
        }
        // The ceiling that keeps every settlement of this window computable;
        // see `MAX_HARM` for the derivation.
        if harm > MAX_HARM {
            panic!("harm_too_large");
        }
        // A rejected challenge has no harm to quantify. Requiring the zero
        // explicitly, rather than silently ignoring the argument, means a
        // mis-typed call fails loudly instead of recording a verdict that
        // contradicts its own number.
        if !fraud_proven && harm != 0 {
            panic!("harm_without_verdict");
        }

        let mut ch = Self::load_pending(&env, challenge_id);
        // The window is the settlement unit; an adjudication that arrives once
        // it may be closed cannot be relied on to land before the settlement
        // runs, so it is refused from `closes_at` on.
        let w: ClaimWindow = env
            .storage()
            .persistent()
            .get(&DataKey::Window(ch.cert_id))
            .expect("no_open_window");
        if env.ledger().timestamp() >= w.closes_at {
            panic!("claim_window_closed");
        }
        // An early close under way has already priced this claim; a ruling now
        // would change it under the settlement.
        if env
            .storage()
            .persistent()
            .has(&DataKey::Settling(ch.cert_id))
        {
            panic!("settlement_in_progress");
        }

        // ---- R4. The arbiter may ADD to what the contract proved. They may
        // never CONTRADICT it. ------------------------------------------------
        //
        // The finding: nothing here read `ch.proof_type`, so the arbiter could
        // take an `InsufficientReserve` claim the VAULT ITSELF proved true and
        // write `proven = false, harm = 0` over it. That claim is then
        // "rejected", which makes it a valid key to `close_window_early`, so the
        // arbiter could also end the window on the spot. The fraudulent
        // certificate survives reading `Verified`, the auditor is not slashed,
        // and the honest challenger's bond is forfeited for being demonstrably
        // right. R2 widened this: the arbiter is now the ONLY route to victim
        // compensation, so the same party could both withhold compensation and
        // veto the arithmetic that would have slashed.
        //
        // THE RULE, IN ONE SENTENCE. On a claim carrying an on-chain predicate,
        // the arbiter may not move the verdict and may not move the harm
        // downwards. `fraud_proven` must equal what the predicate recorded at
        // filing, and `harm` may not fall below the number the predicate
        // computed. Everything the arbiter is trusted for still works; the one
        // thing they can no longer do is disagree with arithmetic.
        //
        // WHY NOT SIMPLY REFUSE THE ARBITER ON PREDICATE CLAIMS ALTOGETHER,
        // which is the narrower-looking fix. Because that would delete a
        // capability DESIGN-V2 §10 designs for on purpose: `BoundExceeded` and
        // `ExpiredCertificate` settle in HYGIENE MODE precisely because their
        // counters are evidence and never a loss, and the documented way a real
        // loss behind one of them reaches the waterfall is "a human states a
        // number" — `the_arbiter_still_slashes_the_same_breach_when_it_states_harm`
        // is that design, not an oversight. Blocking the arbiter outright would
        // also remove the only correctly-labelled route to compensating a victim
        // of a reserve shortfall, pushing them onto `FakeSignature` to describe
        // facts that are not a forged signature. The monotone rule closes the
        // veto without costing either.
        //
        // WHY THE HARM FLOOR IS PART OF THE SAME RULE AND NOT AN EXTRA. Without
        // it the veto simply changes units: leaving `proven = true` and writing
        // `harm = 1` over a $1,000 shortfall drops the claim out of the
        // predicate group and shrinks the slash to nothing. A quantitative veto
        // is the same veto. Raising the number stays open because the shortfall
        // is a FLOOR on what was lost, not a ceiling — a victim may well have
        // lost more than the operator failed to commit.
        //
        // WHAT THIS ALSO CLOSES, unasked. `resolve_by_arbiter`'s own doc-comment
        // claimed "no human may declare a breach they say did not happen", and
        // that was only true of a claim filed while NO window was open — one
        // that joins an OPEN window is stored `proven = false` rather than
        // rejected on the spot, and the arbiter could flip it to true. Requiring
        // equality refuses that direction too.
        //
        // `FakeSignature` is untouched: it has no predicate to contradict, it is
        // filed `adjudicated = false`, and adjudicating it is the entire reason
        // this entry point exists.
        if ch.proof_type != ProofType::FakeSignature {
            if fraud_proven != ch.proven {
                panic!("predicate_not_overridable");
            }
            if harm < ch.harm {
                panic!("harm_below_predicate");
            }
        }

        ch.proven = fraud_proven;
        ch.harm = harm;
        ch.adjudicated = true;
        ch.arbitrated = true;
        if fraud_proven {
            ch.victim = victim;
        }
        env.storage()
            .persistent()
            .set(&DataKey::Challenge(challenge_id), &ch);
        Self::bump_instance(&env);
        Self::bump(&env, &DataKey::Challenge(challenge_id));

        // ---- R3. An upheld claim freezes the certificate from here ----------
        //
        // An arbiter-gated claim no longer freezes anything at filing, so that
        // an ignored one buys the griefer nothing. The instant the arbiter
        // UPHOLDS it, though, there is a finding to settle and the collateral
        // must stay put until the window is settled. This is that moment.
        //
        // Idempotent by construction: the value is always
        // `FROZEN_UNTIL_SETTLED`, so any predicate-proven claim or earlier
        // upholding in the same window has written exactly this value already
        // (if there is one; otherwise this is the first freeze). A rejection
        // writes nothing — it neither sets a freeze nor lifts one an earlier
        // upholding wrote; only the settlement lifts it, and the window may be
        // closed early anyway.
        if fraud_proven {
            Self::freeze(&env, ch.cert_id, FROZEN_UNTIL_SETTLED);
        }
    }

    // -----------------------------------------------------------------------
    // DESIGN-V2 §1. Close the window and settle every admitted claim — over
    // as many calls as the window needs, at most `SETTLE_STEP_CLAIMS` claim
    // visits per call.
    //
    // PERMISSIONLESS, AND WHO PAYS FOR IT. Anybody may call this once the
    // window's `closes_at` has passed, and the caller pays the transaction fee.
    // There is deliberately no reward for calling it: a bounty here would be a
    // second pot to game, and there is no need for one, because nobody in the
    // window is paid a stroop until somebody calls it. Every claimant is
    // motivated to be that somebody, and any of them can be. A window backed
    // by a proven or upheld claim keeps the certificate frozen until it is
    // settled, not merely until `closes_at`; so the operator and the auditor,
    // whose collateral it holds, are motivated to call it too.
    //
    // IN STEPS, NOT IN ONE CALL. Nothing caps the number of claims in a window
    // (a cap is a foreclosure tool — see R2's note in `price_fraud`), and a
    // settlement that had to read every claim in one transaction would fail
    // for good once a window held more claims than a transaction can read.
    // With the freeze held until settlement, that would freeze the certificate
    // for ever. So each call does a bounded amount of work, records how far it
    // got in `DataKey::Settling`, and the next call — by anyone — carries on.
    // Once a settlement has started, every later call continues it, whatever
    // the time. Sizing the pots and finishing are calls of their own, so even
    // a one-claim window takes four calls: scan, price, pay, finish (see
    // `SETTLE_STEP_CLAIMS`). `settle_step` describes the passes and exactly
    // what is observable between calls.
    //
    // WHAT "ADMITTED" MEANS, and it is two different questions:
    //
    //   * Was the challenger RIGHT? Answered from the state RECORDED AT FILING,
    //     or by the arbiter (`ch.proven`, `ch.harm`). Never recomputed. This is what makes the
    //     bond safe from a mid-window cure.
    //   * Is the certificate still BROKEN? Answered from LIVE state, read once
    //     per proof type per settlement (see `live_predicate`). This is
    //     the cure check, and it can only ever move in the challenger's favour:
    //     a cured claim gets its bond credited back in full and is simply not paid,
    //     because there is nothing left to compensate.
    //
    // PRO RATA, NOT FIRST-COME. Every pot is divided by each admitted claim's
    // share of the harm that pot is sized against (the hygiene bounty, with
    // no harm to divide by, equally). Nothing reads `claims` order. Two
    // identical claims filed in either order produce byte-identical payouts,
    // which is the property that removes the race rather than relocating it.
    // Splitting the settlement into steps does not change a single payout:
    // every pot is sized from the whole window before anyone is paid.
    // -----------------------------------------------------------------------
    pub fn close_window(env: Env, cert_id: u64) {
        let w: ClaimWindow = env
            .storage()
            .persistent()
            .get(&DataKey::Window(cert_id))
            .expect("no_open_window");
        let progress: Option<Settlement> =
            env.storage().persistent().get(&DataKey::Settling(cert_id));
        match progress {
            // A settlement under way continues, whoever started it — an early
            // close included — and whenever this call is made.
            Some(s) => Self::settle_step(&env, cert_id, &w, s, false),
            None => {
                if env.ledger().timestamp() < w.closes_at {
                    panic!("claim_window_open");
                }
                Self::settle_step(&env, cert_id, &w, Settlement::start(false), true);
            }
        }
    }

    /// DESIGN-V2 §10. Close a window early, on the arbiter's rejection of the
    /// only thing keeping it open.
    ///
    /// ## The abuse this closes
    ///
    /// `FakeSignature` has **no predicate**. A claim carrying it cannot be
    /// evaluated at filing the way a false `InsufficientReserve` claim is, so
    /// it cannot be rejected on the spot — it opens a window and waits for the
    /// arbiter. It used to freeze the certificate for those 72 hours as well:
    /// no attestation, no reserve withdrawal, no allocation release. Anyone
    /// could buy that freeze against any certificate for the price of the
    /// minimum bond, and an arbiter ruling the claim false did nothing to
    /// shorten it.
    ///
    /// **R3 has since removed the freeze from arbiter-gated claims entirely**,
    /// so the abuse this call was built for no longer has anything to buy. This
    /// call is not thereby redundant: an open window still blocks a second
    /// window on the same certificate and still holds the claimants' bonds, and
    /// ending it on the arbiter's rejection is the right outcome rather than
    /// merely the cheap one.
    ///
    /// The fix is to make the arbiter's rejection *end* the window rather than
    /// merely annotate it. The freeze lifts, the certificate survives, and the
    /// window settles through **exactly the same code path** as a natural
    /// close (`settle_step`) — so the bond is forfeited precisely as it
    /// would have been at `closes_at`. **Getting rejected faster is not
    /// cheaper.** That is the property that stops this from becoming a way to
    /// buy a discount on griefing.
    ///
    /// ## The rail that matters: a live claim always runs the full window
    ///
    /// This may only fire when **no other live claim remains**. A live claim
    /// is any other claim in the window that could still be admitted at close:
    ///
    ///   * one the arbiter has **not yet ruled on** (`!adjudicated`) — the
    ///     arbiter may still uphold it, so it is live by definition; and
    ///   * one that is **proven** — whether an arbiter stated it or a
    ///     predicate computed it.
    ///
    /// A proven claim counts as live even if the operator has since cured the
    /// underlying condition. The cure check belongs at close and only ever at
    /// close: reading it here would let an operator cure mid-window, have a
    /// throwaway claim rejected, and cut the window out from under a genuine
    /// victim who had not yet been paid. The conservative reading is the
    /// correct one — the only claims that do not hold a window open are the
    /// ones already known to be **wrong**, by a predicate at filing or by the
    /// arbiter's ruling, which are precisely the claims that would be rejected
    /// and paid nothing anyway.
    ///
    /// So the arithmetic is: this call closes the window only when settling it
    /// right now is *guaranteed* to admit nothing, which makes the early close
    /// indistinguishable in outcome from the close that was coming anyway. A
    /// cheap arbiter-rejected claim can never cut short a window a genuine
    /// claimant is standing in.
    ///
    /// ## In steps, like every settlement
    ///
    /// The live-claim check runs inside the batched settlement's scan, which
    /// reads at most `SETTLE_STEP_CLAIMS` claims per call. So an early close is
    /// refused outright (`window_too_large_to_close_early`) for a window
    /// holding more claims than that: the arbiter's own call then always scans
    /// the whole window, and a live claim anywhere in it panics
    /// `live_claim_remains` with nothing recorded. A larger window settles
    /// normally from `closes_at`. While an early close is under way nothing
    /// may join the window and the arbiter may not rule in it
    /// (`settlement_in_progress`), so the claims it checked cannot change
    /// under it. Once started it may be continued by this call (any key) or by
    /// `close_window`, by anyone.
    ///
    /// ## Authority
    ///
    /// Arbiter-only, and only against a claim the arbiter actually ruled on
    /// and ruled **false** (`arbitrated && adjudicated && !proven`). A claim a
    /// *predicate* found false at filing is not a key to this door: nobody
    /// exercised judgement on it, and it was already free to file.
    ///
    /// The key claim is not checked for membership of this window, nor for
    /// still being `Pending`: any claim on the same certificate that the
    /// arbiter ruled false opens the door, including one from an earlier,
    /// already-settled window. The live-claim rail above is what bounds it.
    ///
    /// Kept as its own entry point rather than folded into
    /// `resolve_by_arbiter` so that adjudicating and ending a window stay two
    /// deliberate acts — an arbiter can rule on several claims in a window and
    /// only then decide the window is finished.
    pub fn close_window_early(env: Env, challenge_id: u64) {
        let arbiter: Address = env.storage().instance().get(&DataKey::Arbiter).unwrap();
        arbiter.require_auth();

        let ch = Self::get(&env, challenge_id);
        let progress: Option<Settlement> = env
            .storage()
            .persistent()
            .get(&DataKey::Settling(ch.cert_id));
        if let Some(s) = progress {
            let w: ClaimWindow = env
                .storage()
                .persistent()
                .get(&DataKey::Window(ch.cert_id))
                .expect("no_open_window");
            Self::settle_step(&env, ch.cert_id, &w, s, false);
            return;
        }

        if !(ch.arbitrated && ch.adjudicated) {
            panic!("not_arbitrated");
        }
        if ch.proven {
            panic!("claim_not_rejected");
        }

        let w: ClaimWindow = env
            .storage()
            .persistent()
            .get(&DataKey::Window(ch.cert_id))
            .expect("no_open_window");
        if env.ledger().timestamp() >= w.closes_at {
            // Already closable on its own schedule; `close_window` is the call.
            panic!("claim_window_closed");
        }
        // The live-claim check must be complete inside this call: the scan
        // that runs it reads at most `SETTLE_STEP_CLAIMS` claims per call, and
        // an early close that started on a partial check would shut honest
        // claimants out (`settlement_in_progress`) until somebody else's call
        // reached the live claim. A window this large settles normally, from
        // `closes_at`.
        if w.claims.len() > SETTLE_STEP_CLAIMS {
            panic!("window_too_large_to_close_early");
        }

        Self::settle_step(&env, ch.cert_id, &w, Settlement::start(true), true);
    }

    /// One bounded step of a settlement. Shared by `close_window` and
    /// `close_window_early` so the two cannot drift: an early close forfeits
    /// and returns exactly the same bonds, in exactly the same way, as the
    /// close that was coming anyway.
    ///
    /// FOUR KINDS OF STEP, and each call runs exactly one of them
    /// (`Settlement::phase`):
    ///
    /// 1. SCAN, up to `SETTLE_STEP_CLAIMS` claim visits per call. Read-only.
    ///    Classify every claim, accumulate what the pots are sized from (the
    ///    admitted count, the assessed harm, the shared shortfall, the bonds
    ///    this window will forfeit), and in early mode check that no claim is
    ///    live. The call that reads the last claim stops there.
    /// 2. PRICE, one call, no claim visits. The pots are sized in one go
    ///    (`price`), and from then on they are fixed: the slash and the
    ///    forfeited premium are collected into this contract at that moment.
    /// 3. PAY, up to `SETTLE_STEP_CLAIMS` claim visits per call. Visit every
    ///    claim again and settle it: its verdict is written and its bond,
    ///    share of every pot and bounty move. The claim records are immutable
    ///    by then (nothing may join, nobody may rule), and the live readings
    ///    were taken once in the scan, so a claim classifies the same way in
    ///    both passes. The call that pays the last claim stops there.
    /// 4. FINISH, one call, no claim visits (`finish`): the rounding
    ///    remainders go to the treasury, the allocation retires, the
    ///    certificate is invalidated, `Settled` is set, the window and the
    ///    progress entry are removed and the freeze is cleared.
    ///
    /// `price` and `finish` each touch a dozen or two ledger entries of other
    /// contracts, so neither shares a call with claim visits; the per-call
    /// counts are in `SETTLE_STEP_CLAIMS`. Until then the window still reads as open
    /// (`window_closes_at != 0`), so the vaults stay locked, and `is_settled`
    /// is false.
    ///
    /// WHAT IS OBSERVABLE BETWEEN CALLS. During the scan, nothing: no state
    /// but the progress entry changes. After `price`, the reserve draw, the
    /// slash and the forfeited premium are held by this contract
    /// (`PayoutsHeld`), and this window's forfeited bonds have left
    /// `BondsHeld` for the bounty pool; no claim record has changed yet, but
    /// `get_bonds_held` and `get_bounty_pool` already read as after the
    /// settlement. During the pay
    /// pass, the claims already visited carry their final verdicts and have
    /// been paid; the rest are still `Pending`. Between the last paying call
    /// and `finish`, every claim is final but the window still reads as open. Every pot was sized before the first payment, so the order
    /// in which claims are paid changes nothing.
    ///
    /// Storage lifetime: every call that does not finish rewrites the progress
    /// entry and extends it and the window; every claim read in pass 1 is
    /// extended so pass 2 can still read it.
    fn settle_step(env: &Env, cert_id: u64, w: &ClaimWindow, mut s: Settlement, first: bool) {
        let n = w.claims.len();
        let mut budget = SETTLE_STEP_CLAIMS;

        if s.phase == PHASE_SCAN {
            while budget > 0 && s.cursor < n {
                let id = w.claims.get(s.cursor).unwrap();
                let ch = Self::get(env, id);
                Self::bump(env, &DataKey::Challenge(id));
                if s.early && (!ch.adjudicated || ch.proven) {
                    if first {
                        panic!("live_claim_remains");
                    }
                    // Unreachable: an early close is only started on a window
                    // the first call scans completely, and the window cannot
                    // grow or change while it is settling. Kept as a defence
                    // that fails safe — it abandons the early close and
                    // leaves the window exactly as it was (the scan moves
                    // nothing and writes nothing but the progress entry) —
                    // rather than a panic, which here would wedge the
                    // settlement with the certificate frozen.
                    env.storage()
                        .persistent()
                        .remove(&DataKey::Settling(cert_id));
                    return;
                }
                let opened = id == w.claims.get(0).unwrap();
                match Self::classify(env, &ch, &mut s, opened) {
                    Verdict::ChallengeFails => s.rejected_stake += ch.stake,
                    Verdict::ChallengeWins => {
                        s.admitted += 1;
                        if ch.arbitrated {
                            s.arbitrated_harm += ch.harm;
                        } else if ch.proof_type == ProofType::InsufficientReserve {
                            s.shortfall_claims += 1;
                            // The WORST state the certificate was in at any
                            // filing during the window. Max rather than sum,
                            // and this is the load-bearing choice — see the
                            // rule in `weight`.
                            if ch.harm > s.shortfall {
                                s.shortfall = ch.harm;
                            }
                        }
                    }
                    _ => {}
                }
                s.cursor += 1;
                budget -= 1;
            }
            if s.cursor == n {
                s.phase = PHASE_PRICE;
            }
        } else if s.phase == PHASE_PRICE {
            // A step of its own: no claim visits share this call.
            Self::price(env, cert_id, &mut s);
            s.phase = PHASE_PAY;
            s.cursor = 0;
        } else if s.phase == PHASE_PAY {
            while budget > 0 && s.cursor < n {
                let id = w.claims.get(s.cursor).unwrap();
                let ch = Self::get(env, id);
                let opened = id == w.claims.get(0).unwrap();
                Self::pay_claim(env, id, &ch, &mut s, opened);
                s.cursor += 1;
                budget -= 1;
            }
            if s.cursor == n {
                s.phase = PHASE_FINISH;
            }
        } else {
            // A step of its own: no claim visits share this call.
            Self::finish(env, cert_id, &s);
            return;
        }

        env.storage()
            .persistent()
            .set(&DataKey::Settling(cert_id), &s);
        Self::bump(env, &DataKey::Settling(cert_id));
        Self::bump(env, &DataKey::Window(cert_id));
        Self::bump_instance(env);
    }

    /// The verdict a claim settles to. `ChallengeWins` here means "admitted".
    ///
    /// `opened` is whether this claim is the one that opened the window: the
    /// window's first claim. A window is created holding exactly its opener
    /// and only ever appended to, so `claims[0]` is the opener for the
    /// window's whole life — an abandoned early close leaves the window
    /// untouched, and a later window on the same certificate is a new entry
    /// with its own first claim.
    fn classify(env: &Env, ch: &Challenge, s: &mut Settlement, opened: bool) -> Verdict {
        if !ch.adjudicated && !opened {
            // An arbiter-gated claim nobody ruled on that JOINED a window
            // another claim opened. It added no lock time — the window would
            // have run to `closes_at` without it — and an honest claimant who
            // joins near the end may give the arbiter no time to rule at all.
            // So its bond is credited back in full; it shares in nothing.
            Verdict::Unadjudicated
        } else if !ch.adjudicated || !ch.proven {
            // Wrong at filing, ruled false by the arbiter, or an arbiter-gated
            // claim nobody ruled on that OPENED the window. The only outcome
            // that forfeits a bond, and a later cure cannot launder it into
            // anything else.
            //
            // THE UNRULED OPENER FORFEITS. A `FakeSignature` claim that opens
            // a window and never gets a ruling used to settle with its bond
            // refunded, so opening one held a window open — and the
            // certificate's collateral with it, once a proven claim joined —
            // for 72 hours at no cost but gas. The opener is the claim that
            // bought that time, so the opener carries the risk that the
            // arbiter does not find it worth upholding.
            Verdict::ChallengeFails
        } else if !Self::live_predicate(env, ch, s) {
            // DESIGN-V2 §2, mechanism 2: right at filing, fixed since.
            Verdict::Cured
        } else {
            Verdict::ChallengeWins
        }
    }

    // ---- HOW HARM AGGREGATES ACROSS A WINDOW --------------------------
    //
    // Two kinds of number reach this point and they must not be added up
    // the same way.
    //
    //   * A harm the ARBITER STATED is an assessment of what ONE claimant
    //     lost. Two claimants who each lost $500 lost $1,000 between them,
    //     so these SUM.
    //
    //   * A harm a PREDICATE COMPUTED is a property of the CERTIFICATE.
    //     `InsufficientReserve` reads one shortfall off one vault; ten
    //     people noticing the same $800 hole have not proven $8,000 of
    //     harm. So the shortfall is counted ONCE and SHARED EQUALLY by the
    //     claims standing on it.
    //
    // ATTACK CLOSED: harm amplification. If identical predicate claims
    // summed, anyone could file n copies of the same true proof and drive
    // `payable` — and with it the auditor's slash — to n times the real
    // shortfall, up to the whole allocation, for n minimum bonds. The
    // waterfall's "capped by proven harm" rail would be capped by proven
    // harm times a number the attacker picks.
    //
    // Equal shares rather than pro rata within the predicate group because
    // the predicate cannot tell the claimants apart: it reads the vault,
    // not the victims. Equality is also the only order-independent answer.

    /// How much of the harm an admitted claim is entitled to a share of. Not
    /// the same as `ch.harm` — see the aggregation rule above.
    fn weight(ch: &Challenge, s: &Settlement) -> i128 {
        if ch.arbitrated {
            ch.harm
        } else if ch.proof_type == ProofType::InsufficientReserve {
            s.shortfall / s.shortfall_claims
        } else {
            // Both hygiene predicates. True, but a counter is never a loss.
            0
        }
    }

    /// An admitted claim's share of the victim pots: its assessed harm if an
    /// arbiter assessed it, nothing otherwise (R2, in `price_fraud`).
    fn victim_weight(ch: &Challenge) -> i128 {
        if ch.arbitrated {
            ch.harm
        } else {
            0
        }
    }

    /// Pass 2's visit to one claim: write its verdict and credit what it is
    /// owed. No token moves here: every amount is credited to its recipient's
    /// payout balance (`credit`), withdrawn later by `withdraw_payout`. The
    /// money is already in this contract — bonds since filing, every pot
    /// since `price`.
    fn pay_claim(env: &Env, id: u64, ch: &Challenge, s: &mut Settlement, opened: bool) {
        match Self::classify(env, ch, s, opened) {
            // The bond was already released into the free pool by `price`.
            Verdict::ChallengeFails => Self::record(env, id, ch, Verdict::ChallengeFails),
            Verdict::Unadjudicated => {
                Self::return_bond(env, ch);
                Self::record(env, id, ch, Verdict::Unadjudicated);
            }
            Verdict::Cured => {
                Self::return_bond(env, ch);
                Self::record(env, id, ch, Verdict::Cured);
            }
            _ => {
                let (to_victim, to_challenger) = if s.total_harm > 0 {
                    // The fraud waterfall's per-claim shares; the pots and the
                    // reasons for each are in `price_fraud`.
                    let w = Self::weight(ch, s);
                    let vw = Self::victim_weight(ch);
                    // Step 1: the victim's share of the reserve draw.
                    let v = Self::share(env, s.victim_pool, vw, s.arbitrated_harm);
                    s.victim_paid += v;
                    // Step 2: the challenger's fee, from the reserve left over.
                    let f = Self::share(env, s.fee_pool, w, s.total_harm);
                    s.fee_paid += f;
                    // Step 3: the victim's share of the slash.
                    let sv = Self::share(env, s.slash_to_victims, vw, s.arbitrated_harm);
                    s.slash_victims_paid += sv;
                    // Step 4: the victim's share of the forfeited premium.
                    let p = Self::share(env, s.premium_received, vw, s.arbitrated_harm);
                    s.premium_paid += p;
                    (v + sv + p, f)
                } else {
                    // Hygiene: an equal share of the one bounty, reserved at
                    // pricing.
                    (0, s.bounty_share)
                };
                Self::credit(env, &ch.victim, to_victim);
                Self::credit(env, &ch.challenger, to_challenger);
                // Step 6: every admitted challenger's bond is credited back.
                Self::return_bond(env, ch);
                Self::record(env, id, ch, Verdict::ChallengeWins);
            }
        }
    }

    /// The last step of a settlement: everything certificate-level.
    fn finish(env: &Env, cert_id: u64, s: &Settlement) {
        env.storage().persistent().remove(&DataKey::Window(cert_id));
        env.storage()
            .persistent()
            .remove(&DataKey::Settling(cert_id));

        if s.admitted == 0 {
            // Nothing survived. Either every claim was cured, or none was ever
            // upheld. The certificate lives, and the freeze lifts so the
            // operator's reserve and the auditor's allocation can unwind on
            // their own schedule again. A fresh window may open later.
            Self::freeze(env, cert_id, 0);
            return;
        }

        env.storage()
            .persistent()
            .set(&DataKey::Settled(cert_id), &true);
        // `Settled` is what refuses a second window on a dead certificate. If it
        // archived, every later `challenge` on this certificate would abort on
        // the archived entry instead of being refused cleanly (see defect L2).
        Self::bump(env, &DataKey::Settled(cert_id));

        let registry: Address = env.storage().instance().get(&DataKey::Registry).unwrap();
        let staking: Address = env
            .storage()
            .instance()
            .get(&DataKey::AuditorStaking)
            .unwrap();

        if s.total_harm > 0 {
            let treasury: Address = env.storage().instance().get(&DataKey::Treasury).unwrap();
            // Everything no claim was owed, CREDITED to the treasury like any
            // other recipient (see `credit` for why it is not pushed):
            //
            // * What step 1 did not hand to a victim. Two things land here:
            //   the rounding remainder, because integer division truncates
            //   and the shares can sum to a stroop or two under the pool; and
            //   — since R2 — the whole share of every predicate-computed
            //   claim, which is a real amount and not a rounding crumb. Both
            //   go to the TREASURY rather than to a claimant, because handing
            //   it to "the largest claim" or "the first claim" would make a
            //   payout depend on tie-breaking — which is ordering value, the
            //   exact thing this window exists to destroy. The treasury is
            //   not a party to the window and cannot be gamed into being one.
            //   The rounding part is bounded by (claims - 1) stroops, i.e.
            //   10^-7 USDC each.
            // * Step 2's rounding remainder, the same way.
            // * Step 3: the slash beyond the assessed victims' unpaid harm,
            //   plus its rounding remainder.
            // * Step 4's rounding remainder. It matters more here: any stroop
            //   left behind would silently join the bounty pool, which is
            //   forfeited-bond money and nothing else.
            //
            // Nothing is stranded and nothing is conjured: with these, every
            // pot `price` took delivery of is credited in full.
            let rest = (s.reserve_draw - s.victim_paid)
                + (s.fee_pool - s.fee_paid)
                + (s.slash - s.slash_victims_paid)
                + (s.premium_received - s.premium_paid);
            Self::credit(env, &treasury, rest);
        } else if let Some(pv) = Self::premium_vault(env) {
            // Step 4 in hygiene mode. The auditor was not slashed and nobody is
            // evidenced as harmed, so nothing is forfeited to a victim: accrual
            // stops at the kill, the auditor keeps — and can still claim — the
            // share they earned before it, and the unaccrued remainder goes to
            // the treasury.
            //
            // The remainder is deliberately NOT refunded to the operator.
            // DESIGN-V2 §10 already prices a hygiene kill as costing the
            // operator "their own certificate, their reserve lockup and their
            // premium": both hygiene predicates are manufacturable by the
            // operator at the price of gas, and a refund would make
            // manufacturing one free.
            env.invoke_contract::<i128>(
                &pv,
                &Symbol::new(env, "terminate"),
                Vec::from_array(env, [cert_id.into_val(env)]),
            );
        }

        // Step 5. Retire the allocation: the unslashed remainder goes back to
        // the auditor's FREE stake.
        //
        // ATTACK CLOSED (against the auditor, by omission): stranded capital.
        // Without this the remainder would stay allocated to a dead
        // certificate forever — which is exactly the defect the
        // per-certificate refactor exists to remove, quietly reintroduced.
        env.invoke_contract::<()>(
            &staking,
            &Symbol::new(env, "retire_allocation"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        );

        // Step 6. Kill the certificate. (Every admitted challenger's bond came
        // back in pass 2.)
        Self::invalidate(env, &registry, cert_id);

        // The certificate is dead; there is nothing left for a freeze to
        // protect, and `Settled` refuses any further window on it.
        Self::freeze(env, cert_id, 0);
    }

    /// The claim window, if one is open on this certificate.
    pub fn get_window(env: Env, cert_id: u64) -> Option<ClaimWindow> {
        env.storage().persistent().get(&DataKey::Window(cert_id))
    }

    /// Ledger time at which this certificate's open window may be closed.
    /// `0` means no window is open.
    pub fn window_closes_at(env: Env, cert_id: u64) -> u64 {
        let w: Option<ClaimWindow> = env.storage().persistent().get(&DataKey::Window(cert_id));
        match w {
            None => 0,
            Some(w) => w.closes_at,
        }
    }

    /// Whether this certificate has already been settled through a closed
    /// window. A settled certificate accepts no further claims.
    pub fn is_settled(env: Env, cert_id: u64) -> bool {
        env.storage().persistent().has(&DataKey::Settled(cert_id))
    }

    /// How long a claim window stays open, in ledger seconds.
    pub fn get_claim_window_seconds(env: Env) -> u64 {
        let _ = env;
        CLAIM_WINDOW_SECONDS
    }

    pub fn get_challenge(env: Env, challenge_id: u64) -> Challenge {
        env.storage()
            .persistent()
            .get(&DataKey::Challenge(challenge_id))
            .expect("challenge_not_found")
    }

    pub fn get_treasury(env: Env) -> Address {
        env.storage().instance().get(&DataKey::Treasury).unwrap()
    }

    /// Forfeited bonds the contract holds beyond what it still owes back
    /// (bonds, and settlement payouts a batched settlement is holding — see
    /// `DataKey::PayoutsHeld`). This is the only pot the hygiene bounty is
    /// paid from.
    pub fn get_bounty_pool(env: Env) -> i128 {
        Self::bounty_pool(&env)
    }

    pub fn get_bonds_held(env: Env) -> i128 {
        Self::bonds_held(&env)
    }

    pub fn get_challenge_count(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::ChallengeCount)
            .unwrap_or(0)
    }

    /// Withdraw everything settlements have credited to `to`: returned bonds,
    /// fees, bounties, victim compensation, and for the treasury its share.
    /// Returns the amount sent; with nothing owed it sends nothing and
    /// returns 0, so calling it twice is harmless. Only `to` may call it.
    pub fn withdraw_payout(env: Env, to: Address) -> i128 {
        to.require_auth();
        let key = DataKey::Payout(to.clone());
        let owed: i128 = env.storage().persistent().get(&key).unwrap_or(0);
        if owed <= 0 {
            return 0;
        }
        env.storage().persistent().remove(&key);
        Self::release_payout(&env, owed);
        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(&env.current_contract_address(), &to, &owed);
        owed
    }

    /// What `who` may withdraw with `withdraw_payout`.
    pub fn payout_of(env: Env, who: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::Payout(who))
            .unwrap_or(0)
    }

    // ----- internals -----

    /// Defect L2. Bump the instance entry (which carries the contract's own
    /// code reference) so the contract cannot archive out from under its users.
    fn bump_instance(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    /// Defect L2. Bump one persistent entry.
    fn bump(env: &Env, key: &DataKey) {
        env.storage()
            .persistent()
            .extend_ttl(key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    fn get(env: &Env, challenge_id: u64) -> Challenge {
        env.storage()
            .persistent()
            .get(&DataKey::Challenge(challenge_id))
            .expect("challenge_not_found")
    }

    fn load_pending(env: &Env, challenge_id: u64) -> Challenge {
        let ch = Self::get(env, challenge_id);
        if ch.verdict != Verdict::Pending {
            panic!("already_resolved");
        }
        ch
    }

    /// Open or lift the certificate's freeze, through the Registry.
    ///
    /// DESIGN-V2 §1 asks for the certificate to be frozen while a window is
    /// open — no new attestation, no reserve withdrawal, no allocation release,
    /// and no escape through expiry. Rather than invent a second lock, the
    /// freeze is written as an extension of the **settlement deadline** the
    /// Registry already publishes and that both money contracts already refuse
    /// to release before. One mechanism, three enforcement points, no way for
    /// them to drift apart.
    ///
    /// Only two values are ever written: `FROZEN_UNTIL_SETTLED`, once a proven
    /// or upheld claim backs the window (R3), and 0, by every settlement.
    /// There is no timed freeze; the lock ends when the window is settled.
    fn freeze(env: &Env, cert_id: u64, until: u64) {
        let registry: Address = env.storage().instance().get(&DataKey::Registry).unwrap();
        env.invoke_contract::<()>(
            &registry,
            &Symbol::new(env, "set_claim_freeze"),
            Vec::from_array(env, [cert_id.into_val(env), until.into_val(env)]),
        );
    }

    /// Is the certificate STILL broken, judged on live state?
    ///
    /// This is the cure check and nothing else. It never decides whether the
    /// challenger was right — `ch.proven`, recorded at filing, already did that
    /// and is never revisited. A `false` here never costs the challenger their
    /// bond: it returns it in full (with no fee or bounty) and spares the
    /// certificate.
    ///
    /// `FakeSignature` has no live predicate to re-read. A forged signature
    /// cannot be un-forged, so an arbiter's verdict is not curable and the
    /// recorded value stands.
    ///
    /// READ ONCE PER SETTLEMENT. A settlement may span several calls, and the
    /// live state could move between them. So each predicate is read the first
    /// time the settlement meets a claim of that proof type, the answer is
    /// kept in the progress entry, and every claim of that type — in both
    /// passes, in every call — is judged against that one reading. Claims of
    /// one type can never be split between `Cured` and admitted. (Read lazily
    /// rather than all three up front, because a predicate no claim needs may
    /// not even be readable, e.g. with no router set.)
    fn live_predicate(env: &Env, ch: &Challenge, s: &mut Settlement) -> bool {
        match ch.proof_type {
            ProofType::InsufficientReserve => *s
                .live_reserve
                .get_or_insert_with(|| Self::insufficient_reserve_harm(env, ch.cert_id) > 0),
            ProofType::BoundExceeded => *s
                .live_bound
                .get_or_insert_with(|| Self::verify_bound_exceeded(env, ch.cert_id)),
            ProofType::ExpiredCertificate => *s
                .live_expired
                .get_or_insert_with(|| Self::verify_expired_certificate(env, ch.cert_id)),
            ProofType::FakeSignature => ch.proven,
        }
    }

    /// A claim rejected on the spot in `challenge` (false at filing, no window
    /// open): the bond is forfeited. (Inside a settlement the same release
    /// happens for the whole window at once, in `price`.)
    /// It stays in the contract and stops being owed back, which is what makes
    /// it available as hygiene bounty for a genuine challenge (including one
    /// admitted in the same window).
    fn reject(env: &Env, challenge_id: u64) {
        let ch = Self::get(env, challenge_id);
        Self::release_bond_liability(env, ch.stake);
        Self::record(env, challenge_id, &ch, Verdict::ChallengeFails);
    }

    /// The `InsufficientReserve` predicate and its quantity: the reserve
    /// shortfall of an ATTESTED certificate, and zero for any other.
    ///
    /// Before `attest` there is no promise to break. A published certificate
    /// is unfunded until its operator deposits, and that is exactly the gap
    /// `attest`'s own funding check (DESIGN-V2 §4) covers: an auditor cannot
    /// sign a certificate whose reserve is short. Without this gate the bare
    /// shortfall was true for every certificate between `publish` and the
    /// first deposit, so anyone could freeze one, wait out the window and
    /// have settlement invalidate it, bond refunded, for the price of gas.
    ///
    /// The status is read before the vault, and both the filing evaluation in
    /// `challenge` and the cure check in `live_predicate` go through here, so
    /// the two cannot disagree about which certificates the proof applies to.
    /// A certificate only leaves `Verified` by being invalidated, and that
    /// happens in settlement after every `live_predicate` call for the window
    /// has run; `Settled` then refuses any later claim, so nothing
    /// re-evaluates the predicate against a certificate settlement killed.
    fn insufficient_reserve_harm(env: &Env, cert_id: u64) -> i128 {
        if !Self::cert_is_verified(env, cert_id) {
            return 0;
        }
        // Clamped to `MAX_HARM`, so a predicate harm obeys the same ceiling as
        // an arbiter's and an arbiter can always confirm it (R4's floor never
        // sits above the ceiling). The clamp does not change the predicate:
        // a positive shortfall stays positive.
        let short = Self::reserve_shortfall(env, cert_id);
        if short > MAX_HARM {
            MAX_HARM
        } else {
            short
        }
    }

    /// The raw comparison behind `insufficient_reserve_harm`: how far this
    /// certificate's reserve falls short of what it claims, whatever its
    /// status. Call the gated function, not this one, for the proof.
    ///
    /// Zero means no shortfall, so for an attested certificate `> 0` is the
    /// predicate and the value itself is the harm. Keeping the two together means the predicate and the number
    /// it sizes can never be evaluated at two different ledgers, which is
    /// precisely the drift DESIGN-V2 §2 is about.
    ///
    /// The named victim is deliberately NOT part of this number. A named victim
    /// is a filter, not a proof: receiving a payment is evidence of being paid,
    /// not of being harmed. The waterfall neutralises a self-named victim
    /// rather than the predicate trying to authenticate one.
    fn reserve_shortfall(env: &Env, cert_id: u64) -> i128 {
        let registry: Address = env.storage().instance().get(&DataKey::Registry).unwrap();
        let reserve_vault: Address = env
            .storage()
            .instance()
            .get(&DataKey::ReserveVault)
            .unwrap();

        let claimed: i128 = env.invoke_contract(
            &registry,
            &Symbol::new(env, "get_cert_reserve"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        );
        // Per-certificate accounting: the proof compares the certificate's own
        // claim against the certificate's own reserve. A deposit made for any
        // other certificate is invisible here.
        let actual: i128 = env.invoke_contract(
            &reserve_vault,
            &Symbol::new(env, "get_balance"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        );

        if claimed > actual {
            claimed - actual
        } else {
            0
        }
    }

    /// On-chain proof: the router has metered more gross flow against this
    /// certificate than the certificate's own bound allows.
    ///
    /// The router is the source of truth, and it is a sound one: only an
    /// enrolled agent moves the counter, enrollment needs both the agent's and
    /// the certificate operator's signature, and an enrollment is permanent. So
    /// nobody can attach spend to a stranger's certificate, and an operator
    /// cannot walk an agent off a climbing counter onto a fresh certificate.
    ///
    /// An agent that never enrolled meters nothing, so `spent` stays 0 and this
    /// predicate is false — untracked agents cannot be proven against here.
    ///
    /// The arithmetic is unforgeable and the number is still not a loss. See the
    /// hygiene-mode comment on `price_hygiene`.
    fn verify_bound_exceeded(env: &Env, cert_id: u64) -> bool {
        let bound = Self::cert_bound(env, cert_id);
        Self::router_spent(env, cert_id) > bound
    }

    /// On-chain proof of DESIGN-V2 §7: the router recorded a payment that
    /// settled late enough, and was large enough, to be evidence that the
    /// certificate's covenant outlived the certificate.
    ///
    /// All three §7 conditions must hold:
    ///
    /// 1. The payment settled after `expires_at + GRACE_WINDOW_SECONDS`.
    /// 2. Its value was at least `DE_MINIMIS_FLOOR_BPS` of the certificate's
    ///    bound.
    /// 3. The certificate was not renewed, and is not already invalid.
    ///
    /// **Which payment.** The router records exactly one post-expiry pair for
    /// this purpose: `max_payment` and `max_payment_at`, the largest late
    /// payment and when it settled. Conditions 1 and 2 are applied to that one
    /// pair. That is deliberately conservative in one direction: if the largest
    /// late payment landed inside the grace window while a smaller, later one
    /// cleared both tests, this returns false. Upholding fewer real breaches is
    /// the safe error here — the cost of a false negative is a certificate that
    /// lives out its term, and the cost of a false positive is an honest
    /// certificate killed. Recording a per-payment history to close the gap
    /// would put unbounded storage on the router's x402 hot path.
    ///
    /// **Renewal, condition 3.** This registry has no in-place extension —
    /// `expires_at` is immutable once published — so renewing means publishing a
    /// fresh certificate for the same agent, which re-points the agent's
    /// mapping. If the agent's current certificate is no longer this one, the
    /// covenant moved and this certificate's late activity is not evidence
    /// against it. Note the timing is coarser than §7's wording: §7 says "not
    /// renewed **before** the payment", and this asks "not renewed as of
    /// resolution". A renewal filed after the late payment therefore also
    /// defeats the proof, which is a cure path in the sense of §2. A renewal
    /// before the filing makes the claim false at filing, so it is rejected
    /// and its bond forfeited. A renewal after the filing cannot happen before
    /// settlement: the proven claim freezes the certificate until its window is
    /// settled (`FROZEN_UNTIL_SETTLED`), and the Registry refuses to publish a
    /// renewal for the agent while it is frozen (`claim_window_open`). So a
    /// claim proven at filing is not cured by renewal. The coarseness
    /// itself remains, errs toward not killing a certificate, and is recorded
    /// as an open gap in `docs/DESIGN-V2.md` §10 rather than silently
    /// accepted.
    ///
    /// An agent that never enrolled has no post-expiry record at all, so the
    /// predicate is false for it.
    fn verify_expired_certificate(env: &Env, cert_id: u64) -> bool {
        // Condition 3, first, because it is the cheapest and the most decisive.
        // Already-invalid certificates are excluded too: there is nothing left
        // to kill, and a second hygiene bounty for the same dead certificate
        // would be a slow drain on the forfeited-bond pool.
        if !Self::cert_is_verified(env, cert_id) {
            return false;
        }
        let agent = Self::cert_agent(env, cert_id);
        if Self::current_cert_of_agent(env, &agent) != cert_id {
            return false;
        }

        let pe = Self::router_post_expiry(env, cert_id);
        if pe.count == 0 {
            return false;
        }

        // Condition 1: after expiry PLUS the grace window. `expires_at` is read
        // live from the Registry rather than from the router's enrollment-time
        // snapshot, so the certificate the challenge names is the one the window
        // is measured against.
        let expires_at = Self::cert_expires_at(env, cert_id);
        let deadline = expires_at.saturating_add(GRACE_WINDOW_SECONDS);
        if pe.max_payment_at <= deadline {
            return false;
        }

        // Condition 2: at least 0.1% of THIS certificate's bound.
        let floor = Self::cert_bound(env, cert_id) * DE_MINIMIS_FLOOR_BPS / 10_000;
        pe.max_payment >= floor
    }

    // ----- reads on the other contracts ----------------------------------

    fn router(env: &Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::Router)
            .expect("router_not_set")
    }

    /// The PremiumVault, if one was ever wired.
    ///
    /// Optional rather than `expect`ing, unlike `router()`. A deployment that
    /// predates the premium economy — or one whose deploy script skipped
    /// `set_premium_vault` — must still settle, and skipping a step that has no
    /// money behind it is correct. THE TRAP IS ONE `set_router` DOES NOT HAVE
    /// (a missing router panics `router_not_set` at the first read): a
    /// deployment that forgets this wiring looks completely healthy and
    /// silently settles every challenge without step 4. `has_premium_vault()`
    /// exists so a deploy check can catch it.
    fn premium_vault(env: &Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::PremiumVault)
    }

    fn registry(env: &Env) -> Address {
        env.storage().instance().get(&DataKey::Registry).unwrap()
    }

    fn router_spent(env: &Env, cert_id: u64) -> i128 {
        env.invoke_contract(
            &Self::router(env),
            &Symbol::new(env, "spent"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }

    fn router_post_expiry(env: &Env, cert_id: u64) -> PostExpiry {
        env.invoke_contract(
            &Self::router(env),
            &Symbol::new(env, "post_expiry_spent"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }

    fn cert_bound(env: &Env, cert_id: u64) -> i128 {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_cert_bound"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }

    fn cert_expires_at(env: &Env, cert_id: u64) -> u64 {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_cert_expires_at"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }

    /// The instant this certificate's collateral may unwind, read live so that
    /// an open claim window's extension is included — `u64::MAX` while a
    /// window backed by a proven or upheld claim is unsettled. See the R1 rail
    /// in `challenge`.
    fn cert_settlement_deadline(env: &Env, cert_id: u64) -> u64 {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_cert_settlement_deadline"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }

    fn cert_agent(env: &Env, cert_id: u64) -> Address {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_cert_agent"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }

    fn cert_is_verified(env: &Env, cert_id: u64) -> bool {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "is_cert_verified"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }

    fn current_cert_of_agent(env: &Env, agent: &Address) -> u64 {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_cert_id"),
            Vec::from_array(env, [agent.clone().into_val(env)]),
        )
    }

    // ----- the settlement waterfall -------------------------------------
    //
    // ONE rule, applied identically to every proof type:
    //
    //     harm    = raw harm from the predicate, or stated by the arbiter
    //     payable = min(harm, reserve_for_this_cert + allocation_for_this_cert)
    //
    //     1. victim compensation  <- the operator's OWN reserve for THIS cert
    //     2. challenger fee       <- the same reserve, % of PROVEN HARM
    //     3. auditor slash        -> arbiter-assessed victims' UNPAID harm
    //                                first, the rest -> the TREASURY; never
    //                                the challenger
    //     4. forfeited premium  -> the victim, capped by uncovered harm;
    //                                the rest (unaccrued, and accrued above
    //                                the cap) -> the PremiumVault's TREASURY
    //     5. allocation retires; unslashed remainder returns to free stake
    //     6. certificate invalidated; challenger's bond credited back
    //
    // Every line closes a specific attack. Before "simplifying" any of them,
    // read the reason attached to it — v1 had none of these and paid a
    // colluding operator the auditor's entire bond for the price of one lie.
    //
    // The pots are sized here, once, from the whole window (`price`), which
    // also takes delivery of the reserve draw and fee, the slash and the
    // forfeited premium into this contract. Each claim's share is CREDITED
    // when pass 2 visits it (`pay_claim`), the remainders are credited to the
    // treasury at the end (`finish`), and every recipient withdraws its own
    // credit (`withdraw_payout`). No step of a settlement transfers a token
    // to an individual — see `credit` for why.

    /// Size every pot — a step of its own, after the scan has read the whole
    /// window.
    ///
    /// `total_harm` is the sum of the admitted claims' weights: their
    /// **recorded** harm, with a shared shortfall counted once (see `weight`).
    /// Each pot is divided by each claim's share of it, except the victim
    /// pots, which divide by `arbitrated_harm`. Nothing reads the order the
    /// claims were filed in.
    fn price(env: &Env, cert_id: u64, s: &mut Settlement) {
        // This window's forfeited bonds stop being owed back now, not one by
        // one as the pay pass reaches them, so that between steps the global
        // counters are exact: another certificate's settlement pricing its
        // bounty in between sees these bonds as the free pool they now are,
        // not as bonds still held. The pay pass only records the verdicts.
        if s.rejected_stake > 0 {
            Self::release_bond_liability(env, s.rejected_stake);
        }
        if s.admitted == 0 {
            return;
        }
        let shared = if s.shortfall_claims > 0 {
            (s.shortfall / s.shortfall_claims) * s.shortfall_claims
        } else {
            0
        };
        s.total_harm = s.arbitrated_harm + shared;
        if s.total_harm > 0 {
            Self::price_fraud(env, cert_id, s);
        } else {
            Self::price_hygiene(env, s);
        }
    }

    fn price_fraud(env: &Env, cert_id: u64, s: &mut Settlement) {
        let staking: Address = env
            .storage()
            .instance()
            .get(&DataKey::AuditorStaking)
            .unwrap();
        let vault: Address = env
            .storage()
            .instance()
            .get(&DataKey::ReserveVault)
            .unwrap();
        let total_harm = s.total_harm;

        // The two pots this certificate can be settled against, and nothing
        // else. Both are keyed by cert_id: no other certificate's reserve and no
        // other certificate's allocation is reachable from here.
        let reserve: i128 = env.invoke_contract(
            &vault,
            &Symbol::new(env, "get_balance"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        );
        let allocation: i128 = env.invoke_contract(
            &staking,
            &Symbol::new(env, "get_allocation"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        );

        // The ceiling on the reserve draw plus the slash: together they can
        // never exceed the harm actually proven, nor the collateral this
        // certificate carries. The challenger fee (step 2, out of reserve left
        // after the draw) and the forfeited premium (step 4) are paid on top.
        // `saturating_add`: two token balances, not harms, and `total_harm` is
        // far below `i128::MAX`, so saturating cannot change the minimum.
        let collateral = reserve.saturating_add(allocation);
        let payable = if total_harm < collateral {
            total_harm
        } else {
            collateral
        };

        // ---- WHO MAY BE PAID COMPENSATION -------------------------------
        //
        // R2. Only an ARBITER-ASSESSED claim names a victim the protocol has
        // any reason to believe in. A predicate-computed proof establishes that
        // THE COVENANT WAS BROKEN, not that any particular person was harmed —
        // that is the protocol's own founding principle, and it is exactly why
        // `BoundExceeded` and `ExpiredCertificate` settle in hygiene mode with
        // no victim payment at all. `InsufficientReserve` was treated
        // differently only by inheritance from v1, and the consequence was a
        // High finding:
        //
        //   the certificate-level shortfall is counted once and split equally
        //   between the claims standing on it, each claim pays the address it
        //   named, and an admitted claim gets its bond back in full. So `n`
        //   extra TRUE claims from throwaway addresses cost gas plus 72 hours
        //   of bond float and take `n/(n+1)` of the victim pool from the honest
        //   victim. The contract was trying to compensate victims it has no way
        //   to identify, so whoever showed up in the largest numbers took the
        //   pot.
        //
        // ADDRESS DE-DUPLICATION IS NOT A FIX and was rejected: a sybil farms
        // addresses, and dedupe only raises the price. Nor is a non-refundable
        // filing fee (same — it prices the attack rather than removing it) or a
        // cap on claims per window (the attacker fills the cap and forecloses
        // the honest claimant outright). The dilution is not a bug in the
        // splitting rule; it is the splitting rule being asked a question the
        // predicate cannot answer.
        //
        // So the predicate group is paid NO victim compensation — not from the
        // reserve, not from the slash, not from the premium. Its share of
        // each goes to the TREASURY, which is not a party to the window and
        // cannot be sybilled into being one. Every other number below — the
        // size of the reserve draw, `reserve_left`, the fee pool, the slash —
        // is unchanged, so the operator still pays first and the auditor still
        // covers only the remainder. All that changes is the recipient of the
        // predicate share.
        //
        // THE COST, STATED PLAINLY. The protocol's only trustless proof no
        // longer compensates anyone directly. A victim's compensation now
        // always requires the arbiter to uphold a claim, size it and name them
        // as its victim. That narrows the
        // trustless surface and it contradicts earlier framing; it is recorded
        // in DESIGN-V2 §1 and §10 rather than hidden.
        //
        // `arbitrated_harm` — not `total_harm` — is the denominator every
        // victim payout divides by, and that is load-bearing: dividing by
        // `total_harm` would let a single free predicate claim shave the
        // assessed victim's share and send the difference to the treasury. It
        // also makes the payout independent of how many predicate claims stand
        // beside it, which is the property R2 needs.
        let arbitrated_harm = s.arbitrated_harm;

        // 1. Victim compensation — from the OPERATOR'S OWN RESERVE for THIS
        //    certificate only, split pro rata across every admitted claim that
        //    an arbiter assessed, each to the victim the arbiter named when it
        //    upheld the claim (an admitted arbitrated claim's last ruling was
        //    necessarily an upholding, so `ch.victim` is always the arbiter's
        //    address, never the challenger's suggestion).
        //
        //    ATTACK CLOSED: self-dealing. A colluding operator that gets an
        //    address it controls named as "victim" is moving money from its
        //    left pocket to its right. Manufacturing a proof against yourself
        //    extracts nothing. A challenger naming itself extracts nothing
        //    either: its suggestion is never paid.
        //
        //    ATTACK CLOSED: foreclosure. Under the old lifecycle this pot was
        //    handed whole to whoever settled first. It is now shared by every
        //    arbiter-assessed claim the window admitted, in proportion to the
        //    harm assessed.
        //
        //    ATTACK CLOSED: sybil dilution. See the note above — the shares of
        //    the predicate group are zero here and fall to the treasury.
        //
        //    `reserve_draw` is the whole of step 1 and is sized exactly as it
        //    always was, so `reserve_left`, `residual` and the slash below are
        //    untouched by R2. `victim_pool` is the part of it that has somebody
        //    to go to; the rest falls to the treasury in `finish`.
        let reserve_draw = if payable < reserve { payable } else { reserve };
        let victim_pool = if reserve_draw < arbitrated_harm {
            reserve_draw
        } else {
            arbitrated_harm
        };
        let reserve_left = reserve - reserve_draw;

        // 2. Challenger fees — a percentage of PROVEN HARM, out of the same
        //    reserve, never out of the stake, split pro rata by the harm each
        //    claim proved.
        //
        //    ATTACK CLOSED: bounty-hunting auditors. v1 paid 20% of the
        //    auditor's live stake, so the most profitable target was whoever
        //    had posted the most collateral, regardless of how small the fraud
        //    was.
        //
        //    NOT CLOSED, AND DELIBERATELY SO: sybil claims still split this
        //    pool. R2's fix removes them from the victim pot, not from here,
        //    and that is the right line. This is a BOUNTY for surfacing a fact,
        //    not compensation for a loss. Its total is fixed at 10% of proven
        //    harm (less if the reserve left after step 1 is smaller, nothing if
        //    step 1 drew it all) however many people file, so a sybil cannot
        //    enlarge it — they
        //    can only take a share of one honest challenger's bounty, which is
        //    the same trade the hygiene bounty already makes on purpose ("ONE
        //    flat bounty for the window, split EQUALLY, not one bounty each").
        //    Removing it would need an identity the predicate does not have.
        //    Recorded in DESIGN-V2 §10.
        let mut fee_pool = total_harm * CHALLENGER_FEE_BPS / 10_000;
        if fee_pool > reserve_left {
            fee_pool = reserve_left;
        }

        // Steps 1 and 2 leave the vault here, in one draw into this contract,
        // and are credited to their recipients as the pay pass visits each
        // claim (`finish` credits the treasury the rest). The vault only ever
        // pays this contract, so no recipient can make the draw fail.
        if reserve_draw + fee_pool > 0 {
            Self::pay_from_reserve(
                env,
                &vault,
                cert_id,
                &env.current_contract_address(),
                reserve_draw + fee_pool,
            );
            Self::hold_payout(env, reserve_draw + fee_pool);
        }

        // 3. Auditor slash — to the arbiter-assessed victims' UNPAID harm
        //    first, and only then to the TREASURY.
        //
        //    The draw is the harm the operator's own reserve could not cover,
        //    capped by this certificate's allocation.
        //
        //    VICTIMS FIRST. When the reserve cannot cover what the arbiter
        //    assessed, the slash pays the gap — `arbitrated_harm -
        //    victim_pool`, pro rata by assessed harm, exactly like step 1 —
        //    before the treasury sees a stroop. Victims owed $1,000 against a
        //    $100 reserve and a $600 slash get $700, not $100. Only what
        //    exceeds the assessed victims' unpaid harm goes to the treasury.
        //
        //    ATTACK CLOSED: the prize. Nobody who can trigger a proof can
        //    receive the auditor's money: the challenger never does, and a
        //    victim is paid only what the arbiter assessed and only to the
        //    address the arbiter named. A predicate-only proof assesses no
        //    victim (R2), so its entire slash still goes to the treasury, and
        //    manufacturing a true proof pays nothing however true it is.
        //
        //    ATTACK CLOSED: disproportion. A manufactured $10 breach cannot cost
        //    an auditor a $50,000 bond — it is capped by harm — and one bad
        //    certificate cannot destroy an auditor's whole book, because it is
        //    capped by that certificate's allocation. Aggregating a window does
        //    not widen either cap: it is one slash against one allocation,
        //    sized by the harm of the whole window rather than of one claim.
        //    Who receives it does not change its size.
        //
        //    ONE SLASH, TO THIS CONTRACT. `slash_allocation` pays one address,
        //    so the whole slash is taken once, into this contract, and credited
        //    out from here as pass 2 visits each victim; `finish` credits the
        //    rest to the treasury. The auditor is debited exactly `slash`
        //    either way. While it is held it is counted in `PayoutsHeld`, so
        //    it is never mistaken for bounty-pool money.
        let residual = payable - reserve_draw;
        let slash = if residual < allocation {
            residual
        } else {
            allocation
        };
        let slash_to_victims = if slash < arbitrated_harm - victim_pool {
            slash
        } else {
            arbitrated_harm - victim_pool
        };
        if slash > 0 {
            env.invoke_contract::<()>(
                &staking,
                &Symbol::new(env, "slash_allocation"),
                Vec::from_array(
                    env,
                    [
                        cert_id.into_val(env),
                        env.current_contract_address().into_val(env),
                        slash.into_val(env),
                    ],
                ),
            );
            Self::hold_payout(env, slash);
        }

        // 4. Forfeited premium. The auditor vouched for a certificate that has
        //    now been proven harmful, so they forfeit the yield they have not
        //    already withdrawn. `PremiumVault::forfeit` splits it: accrued-but-
        //    unclaimed to the named recipient, capped below; everything else —
        //    the excess over the cap plus the entire unaccrued remainder — to
        //    the treasury.
        //
        //    THE RECIPIENT IS THIS CONTRACT, not a victim, and that is the only
        //    change the claim window forces on step 4. A window can admit many
        //    victims and `forfeit` pays one address; calling it once per victim
        //    would hand the whole pot to whoever was called first, which is the
        //    ordering value this window exists to remove. So the ChallengeManager
        //    takes delivery and credits the money out pro rata as pass 2 visits
        //    each victim. Until then it is counted in `PayoutsHeld`, so the
        //    bounty pool never sees it.
        //
        //    CONSISTENT WITH RULE 1, and this is the whole reason it is allowed
        //    to reach a victim at all: **the premium is the operator's own
        //    money.** Every stroop in that pot was paid in by this certificate's
        //    operator and has not yet been handed to anyone. Paying a victim out
        //    of it is the same left-pocket-to-right move that makes a
        //    self-dealing operator's "compensation" a wash.
        //
        //    CONSISTENT WITH RULE 3: nothing here can move the auditor's stake.
        //    The vault has no reference to AuditorStaking and moves only tokens
        //    it already holds.
        //
        //    THE CAP is `arbitrated_harm - victim_pool - slash_to_victims`: the
        //    ASSESSED harm neither the operator's reserve nor the slash already
        //    covered. Without it, a large premium could pay victims more than
        //    the harm proven against the certificate, breaking the waterfall's
        //    "capped by proven harm" invariant. It is `arbitrated_harm` and not
        //    `total_harm` for R2's reason: a predicate proof evidences no
        //    victim, so it must not enlarge the pot the named victims share.
        //    When no arbiter assessed anything the cap is zero and the whole
        //    forfeited premium, accrued and unaccrued, goes to the treasury —
        //    unlike hygiene mode, where the auditor keeps what had accrued.
        //
        //    WHY `payable` IS NOT RAISED BY THE FORFEITED PREMIUM. It was
        //    considered and rejected, because it is arithmetically a no-op and a
        //    readability loss. `payable` only ever binds through two mins:
        //    `reserve_draw = min(payable, reserve)` and
        //    `slash = min(payable - reserve_draw, allocation)`. Adding a
        //    premium `P` gives `payable' = min(harm, reserve + allocation + P)`.
        //    If `harm < reserve + allocation` nothing changes at all. Otherwise
        //    `reserve_draw` is `reserve` either way, and `slash` is capped at
        //    `allocation` either way.
        let mut premium_received: i128 = 0;
        if let Some(pv) = Self::premium_vault(env) {
            let victim_cap = arbitrated_harm - victim_pool - slash_to_victims;
            premium_received = env.invoke_contract::<i128>(
                &pv,
                &Symbol::new(env, "forfeit"),
                Vec::from_array(
                    env,
                    [
                        cert_id.into_val(env),
                        env.current_contract_address().into_val(env),
                        victim_cap.into_val(env),
                    ],
                ),
            );
            if premium_received > 0 {
                Self::hold_payout(env, premium_received);
            }
        }

        s.reserve_draw = reserve_draw;
        s.victim_pool = victim_pool;
        s.fee_pool = fee_pool;
        s.slash = slash;
        s.slash_to_victims = slash_to_victims;
        s.premium_received = premium_received;
    }

    /// Hygiene mode: every admitted claim is real, but none of them evidences
    /// harm.
    ///
    /// The certificate is invalidated, the allocation retires in full, the
    /// challengers split a FIXED bounty out of forfeited bonds, and the
    /// operator's reserve is not touched at all. A dead certificate dies without
    /// a payout being invented for it.
    ///
    /// Paid from forfeited bonds only — failed challengers fund successful
    /// hygiene challenges. There is no other pot it could come from: the
    /// reserve is off limits by definition here, and paying it out of the
    /// stake would hand a challenger a slice of the auditor's money, which is
    /// the thing rule 3 exists to forbid. If the pool is short, the bounty is
    /// whatever the pool holds, including nothing. The pool includes the bonds
    /// this window itself forfeits: `price` released them before calling this.
    ///
    /// ONE flat bounty for the window, split EQUALLY, not one bounty each.
    /// Its job is to pay for the gas of killing a dead certificate, and that
    /// job is done once however many people showed up to do it — otherwise
    /// filing n copies of the same hygiene proof would mint n bounties.
    /// Equal shares rather than pro rata because hygiene harm is zero by
    /// definition, so there is no ratio to divide by; equal shares are
    /// order-independent, which is what actually matters here. The remainder
    /// of an unequal division stays in the pool. The shares are reserved in
    /// `PayoutsHeld` until pass 2 credits them.
    fn price_hygiene(env: &Env, s: &mut Settlement) {
        let pool = Self::bounty_pool(env);
        let bounty = if HYGIENE_BOUNTY < pool {
            HYGIENE_BOUNTY
        } else {
            pool
        };
        s.bounty_share = bounty / (s.admitted as i128);
        if s.bounty_share > 0 {
            Self::hold_payout(env, s.bounty_share * (s.admitted as i128));
        }
    }

    /// One claim's share of `pool`: `pool * weight / total`, truncating, with
    /// the product formed in `I256` because it can exceed an `i128` (see
    /// `MAX_HARM`). The weights of a pot sum to at most its `total`, so the
    /// shares sum to at most `pool`, never more, and this can never conjure a
    /// stroop; `finish` routes the shortfall to the treasury so it can never
    /// strand one either. A claim whose share rounds to zero is paid nothing,
    /// which is correct — it proved a share of the loss too small to be
    /// expressible. `pool` and `total` are fixed before the first payment, so
    /// no share depends on the order claims are paid in.
    fn share(env: &Env, pool: i128, weight: i128, total: i128) -> i128 {
        if pool <= 0 || total <= 0 || weight <= 0 {
            return 0;
        }
        I256::from_i128(env, pool)
            .mul(&I256::from_i128(env, weight))
            .div(&I256::from_i128(env, total))
            .to_i128()
            .unwrap()
    }

    // ----- small helpers -------------------------------------------------

    fn pay_from_reserve(env: &Env, vault: &Address, cert_id: u64, to: &Address, amount: i128) {
        env.invoke_contract::<()>(
            vault,
            &Symbol::new(env, "pay_from_reserve"),
            Vec::from_array(
                env,
                [
                    cert_id.into_val(env),
                    to.clone().into_val(env),
                    amount.into_val(env),
                ],
            ),
        );
    }

    fn invalidate(env: &Env, registry: &Address, cert_id: u64) {
        env.invoke_contract::<()>(
            registry,
            &Symbol::new(env, "invalidate"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        );
    }

    /// The bond stops being a bond and becomes a payout credit to its
    /// challenger. The tokens stay where they are.
    fn return_bond(env: &Env, ch: &Challenge) {
        Self::release_bond_liability(env, ch.stake);
        Self::hold_payout(env, ch.stake);
        Self::credit(env, &ch.challenger, ch.stake);
    }

    /// Credit `amount` to `who`'s payout balance. The money must already be
    /// counted in `PayoutsHeld`; crediting moves it from "held for a pot" to
    /// "held for `who`" and changes no total.
    ///
    /// WHY CREDIT AND NOT PUSH. A token transfer to an address that cannot
    /// receive — a G-account without a trustline for the token, say — panics,
    /// and a panic inside a settlement step makes every retry of that step
    /// panic too. With the certificate frozen until the settlement finishes,
    /// one such recipient would freeze it for ever. So a settlement transfers
    /// nothing to any individual: it credits, and each recipient withdraws for
    /// themselves (`withdraw_payout`), where a failure is theirs alone. The
    /// treasury is credited the same way: it is an arbitrary address named at
    /// `initialize`, and could be unable to receive just as well.
    fn credit(env: &Env, who: &Address, amount: i128) {
        if amount <= 0 {
            return;
        }
        let key = DataKey::Payout(who.clone());
        let owed: i128 = env.storage().persistent().get(&key).unwrap_or(0);
        env.storage().persistent().set(&key, &(owed + amount));
        Self::bump(env, &key);
    }

    fn release_bond_liability(env: &Env, amount: i128) {
        let held = Self::bonds_held(env) - amount;
        env.storage()
            .instance()
            .set(&DataKey::BondsHeld, &if held > 0 { held } else { 0 });
        Self::bump_instance(env);
    }

    fn bonds_held(env: &Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::BondsHeld)
            .unwrap_or(0)
    }

    /// What this contract holds beyond the bonds it still owes back and the
    /// settlement payouts it is holding.
    fn bounty_pool(env: &Env) -> i128 {
        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        let held = token::Client::new(env, &token_addr).balance(&env.current_contract_address());
        let owed = Self::bonds_held(env) + Self::payouts_held(env);
        if held > owed {
            held - owed
        } else {
            0
        }
    }

    fn payouts_held(env: &Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::PayoutsHeld)
            .unwrap_or(0)
    }

    /// A settlement took delivery of money it will pay out in a later step.
    fn hold_payout(env: &Env, amount: i128) {
        env.storage()
            .instance()
            .set(&DataKey::PayoutsHeld, &(Self::payouts_held(env) + amount));
        Self::bump_instance(env);
    }

    /// A held settlement payout has been paid out.
    fn release_payout(env: &Env, amount: i128) {
        env.storage()
            .instance()
            .set(&DataKey::PayoutsHeld, &(Self::payouts_held(env) - amount));
        Self::bump_instance(env);
    }

    fn record(env: &Env, challenge_id: u64, ch: &Challenge, verdict: Verdict) {
        let mut resolved = ch.clone();
        resolved.verdict = verdict;
        env.storage()
            .persistent()
            .set(&DataKey::Challenge(challenge_id), &resolved);
        Self::bump_instance(env);
        Self::bump(env, &DataKey::Challenge(challenge_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Ledger as _},
        Env,
    };

    /// The freeze is a cross-contract call into the Registry, and
    /// `resolve_by_arbiter` now makes it when it upholds a claim (R3). These
    /// unit tests are not the cross-contract harness, so the Registry is a stub
    /// that records the last `set_claim_freeze` value and nothing else. What a
    /// freeze actually does to the collateral is asserted in
    /// `integration-tests`.
    #[contract]
    struct RegistryStub;

    #[contracttype]
    enum FreezeKey {
        Until,
    }

    #[contractimpl]
    impl RegistryStub {
        pub fn set_claim_freeze(env: Env, _cert_id: u64, until: u64) {
            env.storage().instance().set(&FreezeKey::Until, &until);
        }
        pub fn get_claim_freeze(env: Env, _cert_id: u64) -> u64 {
            env.storage().instance().get(&FreezeKey::Until).unwrap_or(0)
        }
    }

    /// The freeze the ChallengeManager last wrote into `RegistryStub`.
    fn frozen_until(env: &Env, contract_id: &Address) -> u64 {
        let registry: Address = env
            .as_contract(contract_id, || {
                env.storage().instance().get(&DataKey::Registry)
            })
            .unwrap();
        RegistryStubClient::new(env, &registry).get_claim_freeze(&1u64)
    }

    fn init_client(env: &Env) -> (ChallengeManagerClient<'_>, Address) {
        let registry = env.register(RegistryStub, ());
        let auditor_staking = Address::generate(env);
        let reserve_vault = Address::generate(env);
        let fee_escrow = Address::generate(env);
        let token = Address::generate(env);
        let arbiter = Address::generate(env);
        let treasury = Address::generate(env);

        let contract_id = env.register(ChallengeManager, ());
        let client = ChallengeManagerClient::new(env, &contract_id);
        client.initialize(
            &registry,
            &auditor_staking,
            &reserve_vault,
            &fee_escrow,
            &token,
            &arbiter,
            &treasury,
            &100_0000000i128, // min stake $100
        );
        (client, contract_id)
    }

    #[test]
    #[should_panic(expected = "stake_below_minimum")]
    fn test_challenge_below_min_stake_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _) = init_client(&env);

        let challenger = Address::generate(&env);
        let victim = Address::generate(&env);
        // $10 < $100 min — panics before any token transfer
        client.challenge(
            &challenger,
            &1u64,
            &ProofType::InsufficientReserve,
            &victim,
            &10_0000000i128,
        );
    }

    /// Seed a pending arbiter-gated claim and its open window directly,
    /// bypassing the token transfer in `challenge()`. `FakeSignature` is the
    /// proof type the arbiter is free to decide either way — a predicate-backed
    /// one may only be confirmed (R4) — and it reads no other contract at
    /// filing.
    fn seed_pending(env: &Env, contract_id: &Address) {
        let challenger = Address::generate(env);
        let victim = Address::generate(env);
        env.as_contract(contract_id, || {
            env.storage().persistent().set(
                &DataKey::Challenge(1u64),
                &Challenge {
                    challenger,
                    cert_id: 1,
                    proof_type: ProofType::FakeSignature,
                    victim,
                    stake: 100_0000000,
                    verdict: Verdict::Pending,
                    filed_at: 0,
                    proven: false,
                    harm: 0,
                    adjudicated: false,
                    arbitrated: false,
                },
            );
            let mut claims = Vec::new(env);
            claims.push_back(1u64);
            env.storage().persistent().set(
                &DataKey::Window(1u64),
                &ClaimWindow {
                    cert_id: 1,
                    opened_at: 0,
                    closes_at: CLAIM_WINDOW_SECONDS,
                    claims,
                },
            );
        });
    }

    /// The arbiter states the quantity, but it must be a quantity: a negative
    /// harm is rejected before the verdict is even loaded.
    #[test]
    #[should_panic(expected = "invalid_harm")]
    fn test_arbiter_negative_harm_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);
        client.resolve_by_arbiter(&1u64, &true, &-1i128, &Address::generate(&env));
    }

    /// A rejected challenge has no harm to quantify. Stating one anyway is a
    /// contradiction, and fails loudly rather than being silently ignored.
    #[test]
    #[should_panic(expected = "harm_without_verdict")]
    fn test_arbiter_harm_without_a_fraud_verdict_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);
        client.resolve_by_arbiter(&1u64, &false, &100_0000000i128, &Address::generate(&env));
    }

    /// The arbiter adjudicates one claim; the money still moves at window
    /// close, over the whole window. The recorded verdict and quantity are what
    /// `close_window` later divides by.
    #[test]
    fn test_arbiter_records_verdict_and_quantity_without_settling() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);

        client.resolve_by_arbiter(&1u64, &true, &250_0000000i128, &Address::generate(&env));

        let ch = client.get_challenge(&1u64);
        assert!(ch.adjudicated);
        assert!(ch.proven);
        assert_eq!(ch.harm, 250_0000000);
        // Nothing settled: the verdict is still Pending until the window closes.
        assert!(ch.verdict == Verdict::Pending);
        assert_eq!(client.window_closes_at(&1u64), CLAIM_WINDOW_SECONDS);
        assert!(!client.is_settled(&1u64));
    }

    /// Adjudication belongs to the window it was filed in. Once the window can
    /// be closed, the arbiter is too late — anyone may settle it from then on,
    /// so a new number could not be relied on to land before it is priced.
    /// Asserted at exactly `closes_at`.
    #[test]
    #[should_panic(expected = "claim_window_closed")]
    fn test_arbiter_cannot_adjudicate_after_the_window_closes() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);
        env.ledger().set_timestamp(CLAIM_WINDOW_SECONDS);
        client.resolve_by_arbiter(&1u64, &true, &1i128, &Address::generate(&env));
    }

    /// A window cannot be closed before its time. Anyone may call it, but not
    /// early — otherwise the aggregation window is whatever the fastest
    /// claimant says it is, which is the race all over again.
    #[test]
    #[should_panic(expected = "claim_window_open")]
    fn test_close_before_the_window_expires_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);
        env.ledger().set_timestamp(CLAIM_WINDOW_SECONDS - 1);
        client.close_window(&1u64);
    }

    #[test]
    #[should_panic(expected = "no_open_window")]
    fn test_close_without_a_window_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _) = init_client(&env);
        client.close_window(&99u64);
    }

    // ---- InsufficientReserve needs an attested certificate --------------

    /// Stubs for the reserve-proof tests, in their own module because a
    /// `#[contractimpl]` function name may appear only once per module and
    /// `RegistryStub` above already defines `set_claim_freeze`.
    mod reserve_stubs {
        use soroban_sdk::{contract, contractimpl, contracttype, Env};

        /// A Registry stub with just what `challenge` reads for an
        /// `InsufficientReserve` claim: the settlement deadline, the claimed
        /// reserve and the attestation status. The status is settable so one
        /// stub serves both the Pending and the Verified case.
        #[contract]
        pub struct CertRegistryStub;

        #[contracttype]
        enum StubKey {
            Verified,
            Freeze,
        }

        #[contractimpl]
        impl CertRegistryStub {
            pub fn set_verified(env: Env, verified: bool) {
                env.storage().instance().set(&StubKey::Verified, &verified);
            }
            pub fn is_cert_verified(env: Env, _cert_id: u64) -> bool {
                env.storage()
                    .instance()
                    .get(&StubKey::Verified)
                    .unwrap_or(false)
            }
            pub fn get_cert_reserve(_env: Env, _cert_id: u64) -> i128 {
                10_000_0000000
            }
            pub fn get_cert_settlement_deadline(_env: Env, _cert_id: u64) -> u64 {
                u64::MAX
            }
            pub fn set_claim_freeze(env: Env, _cert_id: u64, until: u64) {
                env.storage().instance().set(&StubKey::Freeze, &until);
            }
            pub fn get_claim_freeze(env: Env, _cert_id: u64) -> u64 {
                env.storage().instance().get(&StubKey::Freeze).unwrap_or(0)
            }
        }

        /// A reserve vault holding nothing for any certificate: the state of
        /// a certificate between `publish` and the operator's first deposit.
        #[contract]
        pub struct EmptyVaultStub;

        #[contractimpl]
        impl EmptyVaultStub {
            pub fn get_balance(_env: Env, _cert_id: u64) -> i128 {
                0
            }
        }
    }
    use reserve_stubs::{CertRegistryStub, CertRegistryStubClient, EmptyVaultStub};

    /// A ChallengeManager wired to the two stubs and a real token, plus a
    /// challenger funded for one minimum bond.
    fn init_reserve_case(
        env: &Env,
        verified: bool,
    ) -> (ChallengeManagerClient<'_>, Address, Address) {
        let registry = env.register(CertRegistryStub, ());
        CertRegistryStubClient::new(env, &registry).set_verified(&verified);
        let vault = env.register(EmptyVaultStub, ());
        let token = env
            .register_stellar_asset_contract_v2(Address::generate(env))
            .address();

        let contract_id = env.register(ChallengeManager, ());
        let client = ChallengeManagerClient::new(env, &contract_id);
        client.initialize(
            &registry,
            &Address::generate(env),
            &vault,
            &Address::generate(env),
            &token,
            &Address::generate(env),
            &Address::generate(env),
            &100_0000000i128,
        );

        let challenger = Address::generate(env);
        token::StellarAssetClient::new(env, &token).mint(&challenger, &100_0000000i128);
        (client, challenger, token)
    }

    /// A published certificate nobody has attested yet carries no promise to
    /// break: its reserve is unfunded because funding is what `attest` checks
    /// for, not because anyone defaulted. An `InsufficientReserve` claim
    /// against it is false at filing, so it is rejected on the spot — no
    /// window, no freeze, bond forfeited — rather than proven, which would
    /// let anyone invalidate any certificate in the publish-to-fund gap for
    /// the price of gas.
    #[test]
    fn test_insufficient_reserve_against_an_unattested_cert_is_rejected() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, challenger, token) = init_reserve_case(&env, false);

        let id = client.challenge(
            &challenger,
            &1u64,
            &ProofType::InsufficientReserve,
            &Address::generate(&env),
            &100_0000000i128,
        );

        let ch = client.get_challenge(&id);
        assert!(!ch.proven);
        assert_eq!(ch.harm, 0);
        assert!(ch.verdict == Verdict::ChallengeFails);
        assert!(client.get_window(&1u64).is_none());
        assert_eq!(client.get_bonds_held(), 0);
        assert_eq!(token::Client::new(&env, &token).balance(&challenger), 0);
    }

    /// The control: the same empty vault behind an ATTESTED certificate is a
    /// real shortfall, proven at filing, and opens a window.
    #[test]
    fn test_insufficient_reserve_against_an_attested_cert_is_proven() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, challenger, _token) = init_reserve_case(&env, true);

        let id = client.challenge(
            &challenger,
            &1u64,
            &ProofType::InsufficientReserve,
            &Address::generate(&env),
            &100_0000000i128,
        );

        let ch = client.get_challenge(&id);
        assert!(ch.proven);
        assert_eq!(ch.harm, 10_000_0000000);
        assert!(ch.verdict == Verdict::Pending);
        assert!(client.get_window(&1u64).is_some());
    }

    // ---- Freeze until settled, and the arbiter names the victim -----------

    /// A claim proven at filing freezes the certificate until the window is
    /// SETTLED, not merely until `closes_at`: the freeze written is `u64::MAX`.
    #[test]
    fn test_a_proven_filing_freezes_until_settled() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, challenger, _token) = init_reserve_case(&env, true);

        client.challenge(
            &challenger,
            &1u64,
            &ProofType::InsufficientReserve,
            &Address::generate(&env),
            &100_0000000i128,
        );

        let registry: Address = env
            .as_contract(&client.address, || {
                env.storage().instance().get(&DataKey::Registry)
            })
            .unwrap();
        let frozen = CertRegistryStubClient::new(&env, &registry).get_claim_freeze(&1u64);
        assert_eq!(frozen, u64::MAX);
    }

    /// The arbiter upholding a claim freezes the certificate until the window
    /// is settled, not merely until `closes_at`.
    #[test]
    fn test_an_upheld_ruling_freezes_until_settled() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);

        client.resolve_by_arbiter(&1u64, &true, &1i128, &Address::generate(&env));
        assert_eq!(frozen_until(&env, &contract_id), u64::MAX);
    }

    /// The freeze outlives `closes_at` and is lifted by the settlement itself.
    /// A later rejection by the arbiter does not lift it; the natural close,
    /// called after `closes_at`, does.
    #[test]
    fn test_close_window_lifts_the_freeze() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);

        client.resolve_by_arbiter(&1u64, &true, &1i128, &Address::generate(&env));
        client.resolve_by_arbiter(&1u64, &false, &0i128, &Address::generate(&env));
        assert_eq!(frozen_until(&env, &contract_id), u64::MAX);

        env.ledger().set_timestamp(CLAIM_WINDOW_SECONDS + 1_000);
        assert_eq!(frozen_until(&env, &contract_id), u64::MAX);
        assert_eq!(client.window_closes_at(&1u64), CLAIM_WINDOW_SECONDS);

        // Scan, price and pay leave it frozen; only the fourth call, `finish`,
        // lifts it.
        for _ in 0..3 {
            client.close_window(&1u64);
            assert_eq!(frozen_until(&env, &contract_id), u64::MAX);
            assert_eq!(client.window_closes_at(&1u64), CLAIM_WINDOW_SECONDS);
        }
        client.close_window(&1u64);
        assert_eq!(frozen_until(&env, &contract_id), 0);
        assert_eq!(client.window_closes_at(&1u64), 0);
        assert!(client.get_challenge(&1u64).verdict == Verdict::ChallengeFails);
    }

    /// The early close is a settlement too, and lifts the freeze the same way.
    #[test]
    fn test_close_window_early_lifts_the_freeze() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);

        client.resolve_by_arbiter(&1u64, &true, &1i128, &Address::generate(&env));
        client.resolve_by_arbiter(&1u64, &false, &0i128, &Address::generate(&env));
        assert_eq!(frozen_until(&env, &contract_id), u64::MAX);

        // Four calls: scan, price, pay, finish. Only the last lifts it.
        for _ in 0..3 {
            client.close_window_early(&1u64);
            assert_eq!(frozen_until(&env, &contract_id), u64::MAX);
        }
        client.close_window_early(&1u64);
        assert_eq!(frozen_until(&env, &contract_id), 0);
        assert_eq!(client.window_closes_at(&1u64), 0);
    }

    /// An upheld ruling replaces the challenger's suggested victim with the
    /// arbiter's. A later upheld ruling wins; a rejection leaves the last
    /// upheld victim in place.
    #[test]
    fn test_the_arbiter_names_the_victim() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);
        let suggested = client.get_challenge(&1u64).victim;

        let first = Address::generate(&env);
        client.resolve_by_arbiter(&1u64, &true, &10i128, &first);
        assert!(client.get_challenge(&1u64).victim == first);
        assert!(first != suggested);

        let second = Address::generate(&env);
        client.resolve_by_arbiter(&1u64, &true, &20i128, &second);
        assert!(client.get_challenge(&1u64).victim == second);

        client.resolve_by_arbiter(&1u64, &false, &0i128, &Address::generate(&env));
        assert!(client.get_challenge(&1u64).victim == second);
    }

    // ---- The harm ceiling: no settlement may be made to overflow ----------

    /// The largest harm an arbiter may state: 10^24 stroops, 10^17 USDC.
    const CEILING: i128 = 1_000_000_000_000_000_000_000_000;

    /// One stroop above the ceiling is refused where it enters, so it can
    /// never reach a settlement that would have to multiply it.
    #[test]
    #[should_panic(expected = "harm_too_large")]
    fn test_arbiter_harm_above_the_ceiling_is_refused() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, contract_id) = init_client(&env);
        seed_pending(&env, &contract_id);
        client.resolve_by_arbiter(&1u64, &true, &(CEILING + 1), &Address::generate(&env));
    }

    /// Stubs for a full fraud settlement, in their own module for the same
    /// one-name-per-module reason as `reserve_stubs`.
    mod settle_stubs {
        use soroban_sdk::{contract, contractimpl, contracttype, Address, Env};

        #[contracttype]
        enum Key {
            Freeze,
        }

        /// Registry: records the freeze, accepts `invalidate`.
        #[contract]
        pub struct SettleRegistryStub;

        #[contractimpl]
        impl SettleRegistryStub {
            pub fn set_claim_freeze(env: Env, _cert_id: u64, until: u64) {
                env.storage().instance().set(&Key::Freeze, &until);
            }
            pub fn get_claim_freeze(env: Env, _cert_id: u64) -> u64 {
                env.storage().instance().get(&Key::Freeze).unwrap_or(0)
            }
            pub fn invalidate(_env: Env, _cert_id: u64) {}
        }

        /// A reserve vault holding the ceiling itself for the certificate, so
        /// the victim pot is as large as a capped harm can make it.
        #[contract]
        pub struct RichVaultStub;

        #[contractimpl]
        impl RichVaultStub {
            pub fn get_balance(_env: Env, _cert_id: u64) -> i128 {
                super::CEILING
            }
            pub fn pay_from_reserve(_env: Env, _cert_id: u64, _to: Address, _amount: i128) {}
        }

        /// Auditor staking with no allocation behind the certificate.
        #[contract]
        pub struct IdleStakingStub;

        #[contractimpl]
        impl IdleStakingStub {
            pub fn get_allocation(_env: Env, _cert_id: u64) -> i128 {
                0
            }
            pub fn slash_allocation(_env: Env, _cert_id: u64, _treasury: Address, _amount: i128) {}
            pub fn retire_allocation(_env: Env, _cert_id: u64) {}
        }
    }

    /// Several claims, each upheld at the ceiling, against a reserve that
    /// holds the ceiling: the fraud waterfall runs to completion without an
    /// arithmetic panic, and the settlement lifts the freeze.
    #[test]
    fn test_a_window_at_the_harm_ceiling_settles() {
        use settle_stubs::{
            IdleStakingStub, RichVaultStub, SettleRegistryStub, SettleRegistryStubClient,
        };
        const CLAIMS: u64 = 3;
        const STAKE: i128 = 100_0000000;
        assert_eq!(CEILING, MAX_HARM);

        let env = Env::default();
        env.mock_all_auths();
        let registry = env.register(SettleRegistryStub, ());
        let token = env
            .register_stellar_asset_contract_v2(Address::generate(&env))
            .address();
        let contract_id = env.register(ChallengeManager, ());
        let client = ChallengeManagerClient::new(&env, &contract_id);
        client.initialize(
            &registry,
            &env.register(IdleStakingStub, ()),
            &env.register(RichVaultStub, ()),
            &Address::generate(&env),
            &token,
            &Address::generate(&env),
            &Address::generate(&env),
            &STAKE,
        );

        // The bonds the claims posted, held by the ChallengeManager.
        token::StellarAssetClient::new(&env, &token).mint(&contract_id, &(STAKE * CLAIMS as i128));
        env.as_contract(&contract_id, || {
            let mut claims = Vec::new(&env);
            for id in 1..=CLAIMS {
                env.storage().persistent().set(
                    &DataKey::Challenge(id),
                    &Challenge {
                        challenger: Address::generate(&env),
                        cert_id: 1,
                        proof_type: ProofType::FakeSignature,
                        victim: Address::generate(&env),
                        stake: STAKE,
                        verdict: Verdict::Pending,
                        filed_at: 0,
                        proven: false,
                        harm: 0,
                        adjudicated: false,
                        arbitrated: false,
                    },
                );
                claims.push_back(id);
            }
            env.storage().persistent().set(
                &DataKey::Window(1u64),
                &ClaimWindow {
                    cert_id: 1,
                    opened_at: 0,
                    closes_at: CLAIM_WINDOW_SECONDS,
                    claims,
                },
            );
            env.storage()
                .instance()
                .set(&DataKey::BondsHeld, &(STAKE * CLAIMS as i128));
        });

        for id in 1..=CLAIMS {
            client.resolve_by_arbiter(&id, &true, &CEILING, &Address::generate(&env));
        }
        let freeze = SettleRegistryStubClient::new(&env, &registry);
        assert_eq!(freeze.get_claim_freeze(&1u64), u64::MAX);

        env.ledger().set_timestamp(CLAIM_WINDOW_SECONDS);
        // Scan, price, pay, finish.
        for _ in 0..4 {
            client.close_window(&1u64);
        }

        assert_eq!(freeze.get_claim_freeze(&1u64), 0);
        assert!(client.is_settled(&1u64));
        for id in 1..=CLAIMS {
            assert!(client.get_challenge(&id).verdict == Verdict::ChallengeWins);
        }
        assert_eq!(client.get_bonds_held(), 0);
    }

    /// The window is 72 hours of ledger time, and it is published so a client
    /// never has to guess.
    #[test]
    fn test_claim_window_is_seventy_two_hours() {
        let env = Env::default();
        let (client, _) = init_client(&env);
        assert_eq!(client.get_claim_window_seconds(), 72 * 60 * 60);
    }
}

#[cfg(test)]
mod settlement_tests;
