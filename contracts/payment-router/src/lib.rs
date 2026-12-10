#![no_std]
//! # PaymentRouter — a SEP-41 token that is also the protocol's spend meter.
//!
//! ## Read this before you use `spent()` for anything
//!
//! The spend counter is **evidence that the covenant was broken**. It is NOT
//! proof that anyone was harmed, and it must never be a payout trigger on its
//! own.
//!
//! `contracts/spend-probe` is the executable proof of that claim, and
//! `payment_router_reproduces_the_dollar_shuttle` below reproduces it against
//! this contract. Cumulative routed spend measures **gross flow**, not loss. A
//! single dollar shuttled between two addresses one operator controls drives
//! `spent` past any bound for the price of gas: every hop is a real, authorized,
//! correctly recorded payment, and nothing leaves the operator's control.
//!
//! So `spent(cert_id) > bound` is sound as a *predicate* — the arithmetic cannot
//! be forged — and worthless as a *settlement rule*. Anything that pays out must
//! size the payout by harm proven to a party outside the operator's control, and
//! cap it by the collateral actually behind the certificate. Wire this counter
//! straight to a payout and you have built a faucet, not an insurance policy.
//!
//! ## Why this contract holds custody instead of wrapping the SAC
//!
//! x402 facilitator settlement requires that paying for a resource is exactly
//! one `transfer(from, to, amount)` call on the asset contract, emitting exactly
//! one transfer event, with no sub-invocations. A router that called through to
//! the underlying USDC SAC on `transfer` would emit two transfer events and a
//! nested invocation, and settlement would break. So the router custodies the
//! underlying USDC (via `deposit`/`withdraw`, which MAY call the SAC) and moves
//! purely **internal** balances on `transfer`.
//! `transfer_emits_exactly_one_event_and_makes_no_sub_invocation` and
//! `metered_transfer_still_emits_exactly_one_transfer_event` prove the hot path
//! stays flat.
//!
//! Because `transfer` may not call out, everything the hot path needs — the
//! agent's certificate and its `expires_at` — is copied into router storage at
//! `enroll` time and read locally afterwards; the halt flag lives in router
//! storage to begin with.

use soroban_sdk::{
    contract, contractimpl, contracttype, symbol_short, token, Address, Env, IntoVal, Map, String,
    Symbol, TryFromVal, Val, Vec,
};

/// Matches the Stellar USDC asset contract, which this token wraps 1:1.
const DECIMALS: u32 = 7;

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

#[contracttype]
#[derive(Clone)]
pub struct AllowanceKey {
    pub from: Address,
    pub spender: Address,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct AllowanceValue {
    pub amount: i128,
    pub expiration_ledger: u32,
}

/// The hot-path copy of an agent's certificate.
///
/// `expires_at` is snapshotted at `enroll` so that `transfer` can decide whether
/// a payment is post-expiry without invoking the Registry. Certificate expiry is
/// immutable in the Registry once published, so the snapshot cannot go stale.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct Enrollment {
    pub cert_id: u64,
    pub expires_at: u64,
}

/// Everything a `spent > bound`-style predicate needs in order to apply §7's
/// grace window and de-minimis floor **later**. This contract records; it does
/// not judge. Applying the window or the floor here would bake two contested
/// parameters into a redeploy-only surface.
#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct PostExpiry {
    /// Cumulative value routed strictly after `expires_at`.
    pub total: i128,
    /// Number of post-expiry payments.
    pub count: u32,
    /// The largest single post-expiry payment, and when it settled — the pair a
    /// de-minimis floor is applied to.
    pub max_payment: i128,
    pub max_payment_at: u64,
    /// When the first post-expiry payment settled — the timestamp a grace window
    /// is measured against.
    pub first_at: u64,
}

/// The Registry's `CertStatus`, mirrored so `enroll` can decode the `status`
/// field of `get_certificate`. Contract values encode an enum by variant name,
/// so these names must match the Registry's. `export = false` keeps it out of
/// this contract's spec: it is not part of the router's ABI.
#[contracttype(export = false)]
#[derive(Clone, Debug, PartialEq)]
enum RegistryCertStatus {
    Pending,
    Verified,
    Invalid,
}

#[contracttype]
#[derive(Clone, Debug, PartialEq)]
pub struct CertConfig {
    /// The operator named on the certificate, snapshotted at first enrollment.
    /// Only this address may halt, resume, or change the cap.
    pub operator: Address,
    /// §6 float cap: the most float a `deposit` by one of this certificate's
    /// agents may bring it to. It is checked on `deposit` only: committed value
    /// the operator transfers in raises the float uncapped, and third-party
    /// payments and balance an agent held before enrolling are not float at
    /// all. So it bounds what agents can deposit, not the balance a stolen
    /// agent key can reach.
    pub float_cap: i128,
    /// §6 kill switch. Operator-only, both directions.
    pub halted: bool,
}

// Storage lifetime — defect L2. Soroban archives instance and persistent
// entries whose TTL lapses, and reaching an archived entry aborts the
// transaction rather than returning a default. Before L2, nothing here extended
// any TTL.
// 17,280 ledgers is one day at the ~5s close; the full reasoning for 120 days
// of runway, a threshold at half of it, and who pays the rent lives on the same
// two constants in `contracts/registry/src/lib.rs`.
const LEDGERS_PER_DAY: u32 = 17_280;
pub const TTL_THRESHOLD: u32 = 60 * LEDGERS_PER_DAY;
pub const TTL_EXTEND_TO: u32 = 120 * LEDGERS_PER_DAY;

#[contracttype]
pub enum DataKey {
    Registry,
    /// The underlying USDC SAC held in custody.
    Token,
    /// Total internal supply. Invariant: never exceeds the router's USDC
    /// balance (equal until a `burn`, or USDC sent to the router directly,
    /// leaves underlying in custody that no balance claims).
    Supply,
    Balance(Address),
    Allowance(AllowanceKey),
    /// agent -> Enrollment. Presence is what "tracked" means (§8).
    Enrolled(Address),
    Cert(u64),
    /// Capital committed to this certificate and still out with its agent (at
    /// most one: `enroll` admits only the Registry's agent): the agent's
    /// deposits plus what the operator paid in, less every outflow, clamped at
    /// zero. Only those two acts commit. A `deposit` is the agent's own
    /// authorized act of committing USDC, so whatever it deposits counts,
    /// whatever its origin. Third-party payments and pre-enrollment balance do
    /// not enter it on arrival, and a self-transfer, which commits nothing,
    /// leaves it unchanged; so it can be less than the agent's balance. It is
    /// what `clawback` may take back.
    Float(u64),
    /// Cumulative gross flow routed by this certificate's agents. Monotone.
    Spent(u64),
    PostExpiry(u64),
}

#[contract]
pub struct PaymentRouter;

#[contractimpl]
impl PaymentRouter {
    // -----------------------------------------------------------------------
    // Setup
    // -----------------------------------------------------------------------

    /// Runs once, in the same operation that creates the contract, so no one can
    /// call it ahead of the deployer and name a Registry of their own.
    pub fn __constructor(env: Env, registry: Address, token: Address) {
        env.storage().instance().set(&DataKey::Registry, &registry);
        env.storage().instance().set(&DataKey::Token, &token);
        env.storage().instance().set(&DataKey::Supply, &0i128);
        Self::bump_instance(&env);
    }

    // -----------------------------------------------------------------------
    // Enrollment — what makes an agent tracked (§8)
    // -----------------------------------------------------------------------

    /// Bind `agent` to `cert_id` and, if this is the certificate's first
    /// enrollment, set its float cap (later enrollments ignore `float_cap`,
    /// though the `enroll` event still carries the value passed).
    ///
    /// **Both the agent and the operator must authorize, and neither alone is
    /// enough.**
    ///
    /// The operator, because enrollment attaches spend to *their* certificate:
    /// the counter it feeds is the evidence a challenge will read, and the float
    /// cap it sets is a claim about their own collateral. If the agent could
    /// enroll alone, anyone could bind an address they control to a stranger's
    /// certificate and manufacture a `spent > bound` record against them.
    ///
    /// The agent, because enrollment is not free to the agent either: it
    /// subjects every one of that address's transfers to metering and puts the
    /// address under the operator's kill switch. You may not conscript an
    /// address you do not control. If the operator could enroll alone, they
    /// could freeze an unrelated party's balance by halting.
    ///
    /// The operator address is read live from the Registry, so authority follows
    /// the certificate rather than a local admin field.
    ///
    /// **Only the certificate's own agent can be enrolled, and only on a
    /// certificate that is neither invalid nor expired.** Without the agent
    /// check, an operator could enroll any second address it controls and
    /// route through it, and the counter would stop being the named agent's
    /// conduct (`not_cert_agent`). An Invalid certificate has nothing left to
    /// meter (`cert_invalid`), and enrolling after `expires_at` would book every
    /// payment as post-expiry from the first one (`cert_expired`; strict `>`,
    /// as in the meter). A Pending certificate is accepted on purpose: neither
    /// the SDK's `enrollAgent` nor the MCP `enroll_agent` tool orders
    /// enrollment after `attest`, and metering before attestation only records.
    pub fn enroll(env: Env, agent: Address, cert_id: u64, float_cap: i128) {
        agent.require_auth();

        let operator = Self::cert_operator(&env, cert_id);
        operator.require_auth();

        if float_cap <= 0 {
            panic!("invalid_float_cap");
        }
        if env
            .storage()
            .persistent()
            .has(&DataKey::Enrolled(agent.clone()))
        {
            // An agent's binding is permanent, whether the second enrollment
            // names the same certificate or a different one. Re-binding would
            // let an operator walk an agent off a certificate whose counter is
            // climbing and onto a fresh one, which would make the counter
            // worthless as evidence. A new agent address is the supported path.
            panic!("already_enrolled");
        }

        if Self::cert_agent(&env, cert_id) != agent {
            panic!("not_cert_agent");
        }
        if Self::cert_status(&env, cert_id) == RegistryCertStatus::Invalid {
            panic!("cert_invalid");
        }
        let expires_at = Self::cert_expires_at(&env, cert_id);
        if env.ledger().timestamp() > expires_at {
            panic!("cert_expired");
        }
        env.storage().persistent().set(
            &DataKey::Enrolled(agent.clone()),
            &Enrollment {
                cert_id,
                expires_at,
            },
        );

        // The first enrollment fixes the certificate's config; later agents on
        // the same certificate inherit it rather than resetting the cap.
        if !env.storage().persistent().has(&DataKey::Cert(cert_id)) {
            env.storage().persistent().set(
                &DataKey::Cert(cert_id),
                &CertConfig {
                    operator,
                    float_cap,
                    halted: false,
                },
            );
        }

        // The enrollment and the certificate config are what make an agent
        // tracked. If the enrollment archived, `is_tracked` would abort rather
        // than answer; if either did, so would the meter, the kill switch and
        // the float cap. This bump starts their lifetime; every path that
        // routes value for a tracked address extends it again (`tracked`).
        Self::bump_instance(&env);
        Self::bump(&env, &DataKey::Enrolled(agent.clone()));
        Self::bump(&env, &DataKey::Cert(cert_id));

        env.events()
            .publish((symbol_short!("enroll"), agent), (cert_id, float_cap));
    }

    pub fn is_tracked(env: Env, agent: Address) -> bool {
        env.storage().persistent().has(&DataKey::Enrolled(agent))
    }

    /// The certificate an agent is bound to, or `None` if untracked.
    pub fn cert_of(env: Env, agent: Address) -> Option<u64> {
        Self::enrollment(&env, &agent).map(|e| e.cert_id)
    }

    // -----------------------------------------------------------------------
    // Metering views
    // -----------------------------------------------------------------------

    /// Cumulative **gross flow** routed by this certificate. See the header:
    /// this is not a measure of loss and must never size a payout on its own.
    pub fn spent(env: Env, cert_id: u64) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::Spent(cert_id))
            .unwrap_or(0)
    }

    /// Gross flow routed strictly after the certificate's `expires_at`, plus the
    /// records §7's grace window and de-minimis floor need. Neither is applied
    /// here.
    pub fn post_expiry_spent(env: Env, cert_id: u64) -> PostExpiry {
        Self::post_expiry_of(&env, cert_id)
    }

    // -----------------------------------------------------------------------
    // Float cap (§6)
    // -----------------------------------------------------------------------

    pub fn float(env: Env, cert_id: u64) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::Float(cert_id))
            .unwrap_or(0)
    }

    pub fn float_cap(env: Env, cert_id: u64) -> i128 {
        Self::cert_config(&env, cert_id).float_cap
    }

    /// Operator-only. Lowering the cap does not claw back float already held; it
    /// only refuses further deposits.
    pub fn set_float_cap(env: Env, cert_id: u64, float_cap: i128) {
        let mut cfg = Self::cert_config(&env, cert_id);
        cfg.operator.require_auth();
        if float_cap <= 0 {
            panic!("invalid_float_cap");
        }
        let old = cfg.float_cap;
        cfg.float_cap = float_cap;
        env.storage()
            .persistent()
            .set(&DataKey::Cert(cert_id), &cfg);
        Self::bump_instance(&env);
        Self::bump(&env, &DataKey::Cert(cert_id));
        env.events()
            .publish((symbol_short!("cap_set"), cert_id), (old, float_cap));
    }

    // -----------------------------------------------------------------------
    // Kill switch (§6)
    // -----------------------------------------------------------------------

    /// Halt routing for a certificate. Operator-only, and deliberately
    /// independent of the challenge system: compromise response must not wait on
    /// a challenge, and halting neither invalidates the certificate nor exposes
    /// the auditor to a slash.
    ///
    /// While halted, no enrolled agent of this certificate can move value —
    /// `transfer`, `transfer_from`, `burn`, `burn_from` and `withdraw` are all
    /// refused. `transfer_from` is included because otherwise an allowance the
    /// thief granted themselves *before* the halt would survive it and keep
    /// draining the float, which would defeat the point of halting first.
    /// Allowances are left recorded, not deleted, so a halt/resume cycle does
    /// not silently destroy legitimate standing approvals.
    ///
    /// The agent key cannot clear this: `resume` authenticates against the
    /// certificate's operator, which is exactly the address a thief holding the
    /// agent key does not have.
    ///
    /// Halting freezes the float rather than rescuing it — `withdraw` is gated
    /// too, so the honest operator cannot get their own money out either. See
    /// `clawback`, which is the recovery door that does not re-arm the thief.
    pub fn halt(env: Env, cert_id: u64) {
        Self::set_halted(&env, cert_id, true);
        env.events().publish((symbol_short!("halt"), cert_id), ());
    }

    pub fn resume(env: Env, cert_id: u64) {
        Self::set_halted(&env, cert_id, false);
        env.events().publish((symbol_short!("resume"), cert_id), ());
    }

    pub fn is_halted(env: Env, cert_id: u64) -> bool {
        Self::cert_config(&env, cert_id).halted
    }

    /// Sweep a halted certificate's float back from its agent to the operator
    /// (§6): at most `min(balance(agent), float(cert_id))`.
    ///
    /// ## The problem this exists to solve
    ///
    /// `halt` gates `transfer`, `transfer_from`, `burn`, `burn_from` **and**
    /// `withdraw`. `withdraw` has to be gated, or a thief holding the agent key
    /// simply withdraws the float and the kill switch is decorative. But that
    /// gate is symmetric: it also stops the *honest operator* from recovering
    /// their own float, and the only way out was `resume` — which re-arms the
    /// thief. The operator was made to choose between losing the money and
    /// handing it back to the attacker. `clawback` is the third door.
    ///
    /// ## Why this is safe
    ///
    /// Two independent reasons, and both matter:
    ///
    /// 1. **The thief cannot call it.** Authority is the certificate's
    ///    **operator**, read live from the Registry at enrollment and stored in
    ///    `CertConfig` — exactly the address a thief holding the *agent* key
    ///    does not have. It is the same authority that gates `halt`, `resume`
    ///    and `set_float_cap`.
    /// 2. **The money cannot reach a stranger.** The destination is not a
    ///    parameter. It is the operator, and nothing else. And what is swept is
    ///    capped at the float — the capital the operator committed and still
    ///    has out — not the agent's whole balance; see the next section.
    ///
    /// ## Two decisions, stated rather than buried
    ///
    /// **No timelock, deliberately.** A timelock on clawback would be a delay
    /// handed to the thief: the whole point of the halt/clawback pair is that
    /// compromise response is faster than the attacker. A 24-hour clawback
    /// timelock gives an attacker who has *already* got the agent key 24 hours
    /// to find any path out of the router that the halt did not close. And a
    /// timelock buys nothing here that is worth that: the standard reason to
    /// timelock a privileged sweep is to give *depositors* time to exit ahead
    /// of an abusive admin, and the sweep is capped at the operator's own
    /// committed float — see the next paragraph.
    ///
    /// **An operator can sweep their agent's float at will, halt or no halt —
    /// and nothing more.** Say it plainly: outside a compromise, nothing stops
    /// an operator halting their own certificate and clawing the float back at
    /// any moment, without the agent's authorization. That is new authority —
    /// without clawback, `withdraw`, `transfer` and `burn` from the agent's
    /// balance all need the agent's own authorization — granted by the agent's
    /// consent at `enroll`, and it is bounded by the float: value the agent
    /// `deposit`ed, plus value the operator paid in, less everything the agent
    /// has paid out, clamped at zero. Those are the only two acts that commit
    /// money. A deposit commits whatever the agent deposits, whatever its
    /// origin: it needs the agent's own authorization, so an agent that
    /// withdraws a customer's payment and deposits it again has chosen to put
    /// it within reach of this sweep. A self-transfer commits nothing and
    /// leaves the float unchanged. A customer's payment to the agent, a payment
    /// from an agent of another certificate, and a balance held from before
    /// enrolling do not enter the float when they arrive, so unless the agent
    /// deposits them they stay with the agent. Outflows reduce the float first,
    /// so when the agent spends, committed money is treated as spent before
    /// anyone else's: the float can understate what is still committed, never
    /// overstate it.
    ///
    /// **One agent per certificate.** The float is kept per certificate, not
    /// per agent, but `enroll` admits only the Registry's agent for the
    /// certificate, so a certificate has at most one enrolled agent and its
    /// float is that agent's. Two agents under one operator sit on two
    /// certificates with two floats, and each clawback is capped by its own.
    ///
    /// Returns the amount swept. Sweeping an empty balance or an exhausted
    /// float is a no-op that returns `0`, emits nothing and does not panic:
    /// clawback is compromise-response plumbing, and a retry during an incident
    /// must not fail loudly for having nothing left to do.
    pub fn clawback(env: Env, cert_id: u64, agent: Address) -> i128 {
        let cfg = Self::cert_config(&env, cert_id);
        cfg.operator.require_auth();

        // Only while halted. Clawback is not a routine withdrawal path — the
        // halt is the operator's own on-chain statement that this certificate
        // is in incident response, and it is what makes the sweep legible to
        // anybody reading the ledger afterwards.
        if !cfg.halted {
            panic!("not_halted");
        }

        // The agent must belong to *this* certificate. `cert_id` is not
        // redundant with the enrollment: passing both and checking them against
        // each other means a mistyped agent address on a certificate the caller
        // does not operate fails the `agent_not_enrolled` check instead of
        // sweeping a stranger.
        //
        // The agent is a parameter because a certificate may have several
        // enrolled agents (`enroll` lets later agents inherit the config) and
        // the router keeps no certificate -> agents index. Sweeping one named
        // agent per call is the honest shape; a compromise of two keys is two
        // calls.
        let enrollment = match Self::tracked(&env, &agent) {
            Some(e) if e.cert_id == cert_id => e,
            _ => panic!("agent_not_enrolled"),
        };

        // Capped at the float: what the operator committed and still has out.
        // Anything the agent holds above it — a third party's payment, a
        // balance from before enrolling — is the agent's and stays put.
        let amount =
            Self::balance(env.clone(), agent.clone()).min(Self::float(env.clone(), cert_id));
        if amount == 0 {
            return 0;
        }

        // A pure internal balance move: no USDC leaves custody and `Supply` is
        // untouched, so `total_supply() <= usdc(router)` still holds. The
        // operator can `withdraw` from their own balance afterwards on their
        // own authority — that path is not halted unless the operator is itself
        // an enrolled agent of a halted certificate (normally it is not enrolled
        // at all).
        Self::debit(&env, &agent, amount);
        Self::credit(&env, &cfg.operator, amount);

        // The float moves with the balance, using exactly the same rule the hot
        // path uses: it leaves the agent's certificate (by exactly `amount`,
        // since `amount` never exceeds it), and lands on the operator's
        // certificate only if the operator is themselves an enrolled agent
        // somewhere, and then only by what `committed_inflow` allows (they
        // normally are not enrolled at all).
        let reduced = Self::reduce_float(&env, cert_id, amount);
        if let Some(e) = Self::tracked(&env, &cfg.operator) {
            let inflow = Self::committed_inflow(
                &env,
                &agent,
                Some((&enrollment, reduced)),
                e.cert_id,
                amount,
            );
            if inflow > 0 {
                Self::raise_float(&env, e.cert_id, inflow);
            }
        }

        // **The meter is deliberately not touched.** `spent` is evidence that
        // the covenant was broken, and a recovery is not a payment. Metering a
        // clawback would let an operator inflate their own `spent` counter —
        // and, worse, would let a recovery look like the very breach a
        // `BoundExceeded` challenge reads.
        //
        // Routing also stays halted. Clawback neither performs nor implies a
        // resume, so the thief is never re-enabled; recovering the money and
        // re-opening the certificate stay two separate, deliberate acts.

        // Both events on purpose. The `clawback` event is the one an operator
        // audits; the SEP-41 `transfer` event is what keeps any indexer
        // tracking router balances from desynchronising. Emitting `transfer`
        // here does not touch the x402 constraint, which is about what the
        // `transfer` *function* may do on the hot path.
        env.events().publish(
            (
                symbol_short!("transfer"),
                agent.clone(),
                cfg.operator.clone(),
            ),
            amount,
        );
        env.events()
            .publish((symbol_short!("clawback"), cert_id, agent), amount);

        amount
    }

    // -----------------------------------------------------------------------
    // Wrapping the underlying USDC
    // -----------------------------------------------------------------------

    /// Move underlying USDC into custody and credit an equal internal balance.
    ///
    /// For an enrolled agent, a deposit is its deliberate act of committing
    /// USDC to the certificate: the whole amount joins the float (subject to
    /// the cap) and becomes reachable by `clawback`, whatever the USDC's origin.
    /// An agent that withdraws a customer's payment and deposits it again has
    /// committed it.
    ///
    /// This one MAY call the SAC — only `transfer` is constrained by x402.
    pub fn deposit(env: Env, from: Address, amount: i128) {
        from.require_auth();
        Self::check_amount(amount);

        // §6: a deposit that would push the certificate's float above its cap is
        // refused. This bounds what agents deposit; it does not bound an agent's
        // balance, which inbound transfers and pre-enrollment holdings can take
        // past the cap. A halted agent may still deposit.
        if let Some(e) = Self::tracked(&env, &from) {
            let cfg = Self::cert_config(&env, e.cert_id);
            let next = Self::float(env.clone(), e.cert_id)
                .checked_add(amount)
                .expect("float_overflow");
            if next > cfg.float_cap {
                panic!("float_cap_exceeded");
            }
            Self::set_float(&env, e.cert_id, next);
        }

        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &from,
            &env.current_contract_address(),
            &amount,
        );

        Self::credit(&env, &from, amount);
        Self::set_supply(
            &env,
            Self::supply_of(&env)
                .checked_add(amount)
                .expect("supply_overflow"),
        );

        env.events()
            .publish((symbol_short!("deposit"), from), amount);
    }

    /// Burn internal balance and release the underlying USDC back to its holder.
    pub fn withdraw(env: Env, to: Address, amount: i128) {
        to.require_auth();
        Self::check_amount(amount);
        Self::reject_if_halted(&env, &to);

        Self::debit(&env, &to, amount);
        Self::set_supply(&env, Self::supply_of(&env) - amount);
        if let Some(e) = Self::tracked(&env, &to) {
            Self::reduce_float(&env, e.cert_id, amount);
        }

        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &env.current_contract_address(),
            &to,
            &amount,
        );

        env.events()
            .publish((symbol_short!("withdraw"), to), amount);
    }

    // -----------------------------------------------------------------------
    // SEP-41
    // -----------------------------------------------------------------------

    /// The x402 hot path.
    ///
    /// One `require_auth`, an internal balance move, the meter, and exactly one
    /// `transfer` event. No cross-contract call happens here and none may ever
    /// be added — see the header.
    pub fn transfer(env: Env, from: Address, to: Address, amount: i128) {
        from.require_auth();
        Self::do_transfer(&env, &from, &to, amount);
    }

    pub fn transfer_from(env: Env, spender: Address, from: Address, to: Address, amount: i128) {
        spender.require_auth();
        Self::spend_allowance(&env, &from, &spender, amount);
        Self::do_transfer(&env, &from, &to, amount);
    }

    pub fn approve(
        env: Env,
        from: Address,
        spender: Address,
        amount: i128,
        expiration_ledger: u32,
    ) {
        from.require_auth();
        if amount < 0 {
            panic!("invalid_amount");
        }
        if amount > 0 && expiration_ledger < env.ledger().sequence() {
            panic!("expiration_in_past");
        }

        // Deliberately NOT TTL-extended (defect L2). Allowances live in
        // temporary storage and SEP-41 gives them their own expiry: the caller
        // names `expiration_ledger` and `allowance_value` refuses anything past
        // it. Extending the entry's lifetime beyond the expiry the approver
        // chose would be the contract overriding them; letting the temporary
        // entry be evicted early fails closed, to an allowance of zero.
        env.storage().temporary().set(
            &DataKey::Allowance(AllowanceKey {
                from: from.clone(),
                spender: spender.clone(),
            }),
            &AllowanceValue {
                amount,
                expiration_ledger,
            },
        );
        Self::bump_instance(&env);

        env.events().publish(
            (symbol_short!("approve"), from, spender),
            (amount, expiration_ledger),
        );
    }

    pub fn allowance(env: Env, from: Address, spender: Address) -> i128 {
        Self::allowance_value(&env, &from, &spender).amount
    }

    pub fn balance(env: Env, id: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::Balance(id))
            .unwrap_or(0)
    }

    pub fn burn(env: Env, from: Address, amount: i128) {
        from.require_auth();
        Self::do_burn(&env, &from, amount);
    }

    pub fn burn_from(env: Env, spender: Address, from: Address, amount: i128) {
        spender.require_auth();
        Self::spend_allowance(&env, &from, &spender, amount);
        Self::do_burn(&env, &from, amount);
    }

    pub fn decimals(_env: Env) -> u32 {
        DECIMALS
    }

    pub fn name(env: Env) -> String {
        String::from_str(&env, "Bound Routed USDC")
    }

    pub fn symbol(env: Env) -> String {
        String::from_str(&env, "bUSDC")
    }

    /// Total internal supply. Invariant, asserted in the tests: this never
    /// exceeds the router's balance of the underlying USDC (a `burn` leaves the
    /// underlying stranded in custody). Custody is never fractional.
    pub fn total_supply(env: Env) -> i128 {
        Self::supply_of(&env)
    }

    // -----------------------------------------------------------------------
    // Internals
    // -----------------------------------------------------------------------

    fn do_transfer(env: &Env, from: &Address, to: &Address, amount: i128) {
        Self::check_amount(amount);
        Self::reject_if_halted(env, from);

        Self::debit(env, from, amount);
        Self::credit(env, to, amount);

        // The meter. Only a tracked payer moves the counter: an untracked
        // address is not under any certificate's covenant, so its flow is not
        // that certificate's evidence.
        //
        // A self-transfer (`from == to`) is still metered: it is routed flow by
        // a tracked payer, and `spent` is gross flow. Its float effect nets to
        // zero (see `committed_inflow`).
        let payer = Self::tracked(env, from).map(|e| {
            Self::meter(env, &e, to, amount);
            let reduced = Self::reduce_float(env, e.cert_id, amount);
            (e, reduced)
        });
        if let Some(e) = Self::tracked(env, to) {
            // Value arriving at a tracked agent is float only to the extent it
            // is the operator's committed capital (see `committed_inflow`); a
            // third party's payment is the agent's, and stays out of the float
            // so a clawback cannot take it. Committed inflow is counted but not
            // cap-checked: refusing an inbound payment would make an honest
            // agent unable to be paid. The cap constrains only what agents
            // `deposit`, so the float can end up above the cap.
            let inflow = Self::committed_inflow(
                env,
                from,
                payer.as_ref().map(|(p, r)| (p, *r)),
                e.cert_id,
                amount,
            );
            if inflow > 0 {
                Self::raise_float(env, e.cert_id, inflow);
            }
        }

        // Exactly one transfer event, in the standard SEP-41 shape.
        env.events().publish(
            (symbol_short!("transfer"), from.clone(), to.clone()),
            amount,
        );
    }

    fn meter(env: &Env, e: &Enrollment, to: &Address, amount: i128) {
        let spent = Self::spent(env.clone(), e.cert_id)
            .checked_add(amount)
            .expect("spent_overflow");
        env.storage()
            .persistent()
            .set(&DataKey::Spent(e.cert_id), &spent);
        // The spend counter is the evidence `BoundExceeded` is proven from, as
        // the `PostExpiry` record below is for `ExpiredCertificate`. Both have
        // to stay readable past the certificate's own expiry, which is exactly
        // when those proofs get filed.
        Self::bump(env, &DataKey::Spent(e.cert_id));

        let now = env.ledger().timestamp();
        if now > e.expires_at {
            let mut pe = Self::post_expiry_of(env, e.cert_id);
            pe.total = pe.total.checked_add(amount).expect("spent_overflow");
            pe.count = pe.count.checked_add(1).expect("spent_overflow");
            if pe.count == 1 {
                pe.first_at = now;
            }
            if amount > pe.max_payment {
                pe.max_payment = amount;
                pe.max_payment_at = now;
            }
            env.storage()
                .persistent()
                .set(&DataKey::PostExpiry(e.cert_id), &pe);
            Self::bump(env, &DataKey::PostExpiry(e.cert_id));
        }

        env.events().publish(
            (symbol_short!("spend"), e.cert_id),
            (to.clone(), amount, spent),
        );
    }

    fn do_burn(env: &Env, from: &Address, amount: i128) {
        Self::check_amount(amount);
        Self::reject_if_halted(env, from);
        Self::debit(env, from, amount);
        Self::set_supply(env, Self::supply_of(env) - amount);
        if let Some(e) = Self::tracked(env, from) {
            Self::reduce_float(env, e.cert_id, amount);
        }
        env.events()
            .publish((symbol_short!("burn"), from.clone()), amount);
    }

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

    fn check_amount(amount: i128) {
        if amount <= 0 {
            panic!("invalid_amount");
        }
    }

    fn debit(env: &Env, who: &Address, amount: i128) {
        let balance = Self::balance(env.clone(), who.clone());
        if balance < amount {
            panic!("insufficient_balance");
        }
        env.storage()
            .persistent()
            .set(&DataKey::Balance(who.clone()), &(balance - amount));
        Self::bump_instance(env);
        Self::bump(env, &DataKey::Balance(who.clone()));
    }

    fn credit(env: &Env, who: &Address, amount: i128) {
        let balance = Self::balance(env.clone(), who.clone())
            .checked_add(amount)
            .expect("balance_overflow");
        env.storage()
            .persistent()
            .set(&DataKey::Balance(who.clone()), &balance);
        Self::bump_instance(env);
        Self::bump(env, &DataKey::Balance(who.clone()));
    }

    fn allowance_value(env: &Env, from: &Address, spender: &Address) -> AllowanceValue {
        let key = DataKey::Allowance(AllowanceKey {
            from: from.clone(),
            spender: spender.clone(),
        });
        match env.storage().temporary().get::<_, AllowanceValue>(&key) {
            Some(v) if v.expiration_ledger >= env.ledger().sequence() => v,
            _ => AllowanceValue {
                amount: 0,
                expiration_ledger: 0,
            },
        }
    }

    fn spend_allowance(env: &Env, from: &Address, spender: &Address, amount: i128) {
        Self::check_amount(amount);
        let current = Self::allowance_value(env, from, spender);
        if current.amount < amount {
            panic!("insufficient_allowance");
        }
        env.storage().temporary().set(
            &DataKey::Allowance(AllowanceKey {
                from: from.clone(),
                spender: spender.clone(),
            }),
            &AllowanceValue {
                amount: current.amount - amount,
                expiration_ledger: current.expiration_ledger,
            },
        );
    }

    fn enrollment(env: &Env, agent: &Address) -> Option<Enrollment> {
        env.storage()
            .persistent()
            .get(&DataKey::Enrolled(agent.clone()))
    }

    /// `enrollment`, for the paths that route value: when `who` is tracked, it
    /// also extends the enrollment and its certificate config. Those two entries
    /// are read on every routed payment, so an agent that keeps paying (or being
    /// paid) keeps them alive; otherwise they would archive about 120 days after
    /// `enroll` and every later transfer would abort. Views use `enrollment`
    /// and do not pay rent. TTL extension is a host storage operation, not a
    /// sub-invocation, and emits no event, so the x402 hot path stays flat.
    fn tracked(env: &Env, who: &Address) -> Option<Enrollment> {
        let e = Self::enrollment(env, who)?;
        Self::bump(env, &DataKey::Enrolled(who.clone()));
        Self::bump(env, &DataKey::Cert(e.cert_id));
        Some(e)
    }

    fn cert_config(env: &Env, cert_id: u64) -> CertConfig {
        env.storage()
            .persistent()
            .get(&DataKey::Cert(cert_id))
            .expect("cert_not_enrolled")
    }

    fn set_halted(env: &Env, cert_id: u64, halted: bool) {
        let mut cfg = Self::cert_config(env, cert_id);
        cfg.operator.require_auth();
        cfg.halted = halted;
        env.storage()
            .persistent()
            .set(&DataKey::Cert(cert_id), &cfg);
        Self::bump_instance(env);
        Self::bump(env, &DataKey::Cert(cert_id));
    }

    fn reject_if_halted(env: &Env, from: &Address) {
        if let Some(e) = Self::enrollment(env, from) {
            if Self::cert_config(env, e.cert_id).halted {
                panic!("cert_halted");
            }
        }
    }

    fn post_expiry_of(env: &Env, cert_id: u64) -> PostExpiry {
        env.storage()
            .persistent()
            .get(&DataKey::PostExpiry(cert_id))
            .unwrap_or(PostExpiry {
                total: 0,
                count: 0,
                max_payment: 0,
                max_payment_at: 0,
                first_at: 0,
            })
    }

    fn set_float(env: &Env, cert_id: u64, amount: i128) {
        env.storage()
            .persistent()
            .set(&DataKey::Float(cert_id), &amount);
        Self::bump_instance(env);
        Self::bump(env, &DataKey::Float(cert_id));
    }

    /// How much of `amount`, sent by `from` to an agent of `to_cert`, is that
    /// certificate's committed float.
    ///
    /// - The payer is an agent of the same certificate: only `reduced`, what
    ///   the payer's outflow actually took off this float. Since a certificate
    ///   has one agent, that is a self-transfer (directly or via
    ///   `transfer_from`). `reduce_float` clamps at zero, so the outflow may
    ///   have taken off less than `amount`; adding back only what it took keeps
    ///   the float unchanged. Adding back `amount` would let one self-transfer
    ///   launder a customer's payment into float for the next clawback.
    /// - The payer is the certificate's operator: all of `amount`.
    /// - Anyone else — a customer, an untracked address, an agent of another
    ///   certificate even under the same operator: nothing, because the
    ///   operator did not commit it to this certificate.
    fn committed_inflow(
        env: &Env,
        from: &Address,
        payer: Option<(&Enrollment, i128)>,
        to_cert: u64,
        amount: i128,
    ) -> i128 {
        if let Some((p, reduced)) = payer {
            if p.cert_id == to_cert {
                return reduced;
            }
        }
        if *from == Self::cert_config(env, to_cert).operator {
            amount
        } else {
            0
        }
    }

    fn raise_float(env: &Env, cert_id: u64, amount: i128) {
        let next = Self::float(env.clone(), cert_id)
            .checked_add(amount)
            .expect("float_overflow");
        Self::set_float(env, cert_id, next);
    }

    /// Float never goes negative. The balance check in `debit` does not bound
    /// it — an agent can hold balance from before it enrolled, or a third
    /// party's payment, neither of which is counted as float — so clamping at
    /// zero here is what keeps that outflow from driving the float negative,
    /// which would hand later deposits headroom beyond the cap and later
    /// clawbacks less than nothing to take.
    ///
    /// Returns how much was actually taken off the float (`amount`, or less if
    /// the clamp applied), which `committed_inflow` needs.
    fn reduce_float(env: &Env, cert_id: u64, amount: i128) -> i128 {
        let current = Self::float(env.clone(), cert_id);
        let next = current.saturating_sub(amount).max(0);
        Self::set_float(env, cert_id, next);
        current - next
    }

    fn supply_of(env: &Env) -> i128 {
        env.storage().instance().get(&DataKey::Supply).unwrap_or(0)
    }

    fn set_supply(env: &Env, amount: i128) {
        env.storage().instance().set(&DataKey::Supply, &amount);
        Self::bump_instance(env);
    }

    fn registry(env: &Env) -> Address {
        env.storage().instance().get(&DataKey::Registry).unwrap()
    }

    fn cert_operator(env: &Env, cert_id: u64) -> Address {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_cert_operator"),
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

    /// The certificate's status, read out of `get_certificate`. The Registry
    /// has no status-only view that distinguishes Pending from Invalid, so the
    /// certificate is decoded as a map and only `status` is looked up, by name.
    /// That keeps the router independent of the Certificate's other fields.
    fn cert_status(env: &Env, cert_id: u64) -> RegistryCertStatus {
        let cert: Map<Symbol, Val> = env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_certificate"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        );
        let status = cert
            .get(Symbol::new(env, "status"))
            .expect("cert_status_missing");
        RegistryCertStatus::try_from_val(env, &status)
            .unwrap_or_else(|_| panic!("cert_status_unknown"))
    }

    fn cert_expires_at(env: &Env, cert_id: u64) -> u64 {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_cert_expires_at"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }
}

#[cfg(test)]
mod test;
