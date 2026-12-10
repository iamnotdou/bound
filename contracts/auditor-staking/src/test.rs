// USDC amounts are written as <dollars>_<7 decimals>, e.g. 50_000_0000000 is
// $50,000. Clippy reads that as inconsistent grouping and suggests
// 500_000_000_000, which is the same number with the dollar figure no longer
// legible. The grouping is deliberate.
#![allow(clippy::inconsistent_digit_grouping)]

use super::*;
use soroban_sdk::{
    testutils::{Address as _, Ledger as _},
    Env,
};

/// The Registry, as far as this contract is concerned, is one read:
/// `get_cert_settlement_deadline`. `release_allocation` consults it live so an
/// open claim window (DESIGN-V2 §1) can hold an allocation past the deadline
/// snapshotted at attestation.
#[soroban_sdk::contract]
pub struct MockRegistry;

#[soroban_sdk::contractimpl]
impl MockRegistry {
    pub fn set_deadline(env: Env, cert_id: u64, deadline: u64) {
        env.storage().persistent().set(&cert_id, &deadline);
        // Keep the mock itself alive across the long ledger jumps the TTL test
        // makes, so only the staking contract's own entries can archive.
        env.storage().instance().extend_ttl(KEEP_ALIVE, KEEP_ALIVE);
        env.storage()
            .persistent()
            .extend_ttl(&cert_id, KEEP_ALIVE, KEEP_ALIVE);
    }
    pub fn get_cert_settlement_deadline(env: Env, cert_id: u64) -> u64 {
        env.storage().persistent().get(&cert_id).unwrap_or(0)
    }
}

/// Far longer than the contract's own 120-day runway, and under the test
/// host's `max_entry_ttl`.
const KEEP_ALIVE: u32 = 3_000_000;

/// A token whose `transfer` moves nothing, so a slash can run. A real Stellar
/// Asset Contract would archive its own entries across the multi-month ledger
/// jumps the TTL test makes; custody is the integration harness's job.
#[soroban_sdk::contract]
pub struct MockToken;

#[soroban_sdk::contractimpl]
impl MockToken {
    pub fn transfer(env: Env, _from: Address, _to: Address, _amount: i128) {
        env.storage().instance().extend_ttl(KEEP_ALIVE, KEEP_ALIVE);
    }
}

/// The ChallengeManager, as far as `release_allocation` reads it: whether a
/// claim window is open on a certificate. `0` means none, as in the real
/// contract.
#[soroban_sdk::contract]
pub struct MockChallengeManager;

#[soroban_sdk::contractimpl]
impl MockChallengeManager {
    pub fn set_window(env: Env, cert_id: u64, closes_at: u64) {
        env.storage().persistent().set(&cert_id, &closes_at);
    }
    pub fn window_closes_at(env: Env, cert_id: u64) -> u64 {
        env.storage().persistent().get(&cert_id).unwrap_or(0)
    }
}

/// Register a mock ChallengeManager and keep its instance alive across the
/// TTL test's ledger jumps. No window is open until `set_window` says so.
fn register_cm(env: &Env) -> Address {
    let cm = env.register(MockChallengeManager, ());
    env.as_contract(&cm, || {
        env.storage().instance().extend_ttl(KEEP_ALIVE, KEEP_ALIVE)
    });
    cm
}

struct Fixture<'a> {
    registry: MockRegistryClient<'a>,
    cm: MockChallengeManagerClient<'a>,
    client: AuditorStakingClient<'a>,
    treasury: Address,
}

fn setup(env: &Env, min_stake: i128) -> Fixture<'_> {
    let cm = register_cm(env);
    let registry = env.register(MockRegistry, ());
    let token = Address::generate(env);
    let treasury = Address::generate(env);
    let contract_id = env.register(AuditorStaking, ());
    let client = AuditorStakingClient::new(env, &contract_id);
    client.initialize(&cm, &registry, &token, &min_stake);
    Fixture {
        registry: MockRegistryClient::new(env, &registry),
        cm: MockChallengeManagerClient::new(env, &cm),
        client,
        treasury,
    }
}

/// Credit stake directly, bypassing the token transfer: these tests are about
/// the allocation ledger, not custody. Custody is covered end to end by the
/// integration harness, which runs a real Stellar Asset Contract.
fn credit(env: &Env, client: &AuditorStakingClient, auditor: &Address, amount: i128) {
    env.as_contract(&client.address, || {
        env.storage()
            .persistent()
            .set(&DataKey::Stake(auditor.clone()), &amount);
    });
}

#[test]
fn test_not_registered_with_zero_stake() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 500_0000000);
    let auditor = Address::generate(&env);
    assert!(!f.client.is_registered(&auditor));
}

#[test]
fn test_registered_after_sufficient_stake() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 500_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 500_0000000);
    assert!(f.client.is_registered(&auditor));
    assert_eq!(f.client.get_free_stake(&auditor), 500_0000000);
    assert_eq!(f.client.get_allocated(&auditor), 0);
}

#[test]
fn test_not_registered_below_min_stake() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 500_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 100_0000000);
    assert!(!f.client.is_registered(&auditor));
}

/// Registration is judged on *free* stake. An auditor whose whole book is
/// already vouching for live certificates has nothing left to vouch with.
#[test]
fn test_fully_allocated_auditor_is_not_registered() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 500_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);

    f.client.allocate(&auditor, &1u64, &600_0000000, &5_000u64);
    assert_eq!(f.client.get_free_stake(&auditor), 0);
    assert_eq!(f.client.get_stake(&auditor), 600_0000000);
    assert!(!f.client.is_registered(&auditor));
}

#[test]
fn test_allocation_tracks_per_certificate() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 1_000_0000000);

    f.client.allocate(&auditor, &1u64, &300_0000000, &5_000u64);
    f.client.allocate(&auditor, &2u64, &200_0000000, &9_000u64);

    assert_eq!(f.client.get_allocation(&1u64), 300_0000000);
    assert_eq!(f.client.get_allocation(&2u64), 200_0000000);
    assert_eq!(f.client.get_allocated(&auditor), 500_0000000);
    assert_eq!(f.client.get_free_stake(&auditor), 500_0000000);
    assert_eq!(
        f.client.get_allocation_auditor(&1u64),
        Some(auditor.clone())
    );
    // LockedUntil is the latest deadline across the book, and never shortens.
    assert_eq!(f.client.locked_until(&auditor), 9_000);
    assert_eq!(f.client.allocation_unlock_at(&1u64), 5_000);
}

#[test]
#[should_panic(expected = "insufficient_free_stake")]
fn test_cannot_allocate_more_than_free_stake() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);

    f.client.allocate(&auditor, &1u64, &500_0000000, &5_000u64);
    // Only $100 free left; $200 must be refused.
    f.client.allocate(&auditor, &2u64, &200_0000000, &5_000u64);
}

#[test]
#[should_panic(expected = "allocation_below_minimum")]
fn test_allocation_below_min_stake_panics() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 500_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &100_0000000, &5_000u64);
}

#[test]
#[should_panic(expected = "already_allocated")]
fn test_cannot_allocate_twice_to_one_certificate() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &100_0000000, &5_000u64);
    f.client.allocate(&auditor, &1u64, &100_0000000, &5_000u64);
}

#[test]
#[should_panic(expected = "slash_exceeds_allocation")]
fn test_slash_above_allocation_panics() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &100_0000000, &5_000u64);
    f.client.slash_allocation(&1u64, &f.treasury, &200_0000000);
}

/// Retiring an allocation hands the unslashed remainder back as free stake.
/// Storage is emptied too, so nothing is stranded behind a dead certificate.
#[test]
fn test_retire_returns_the_remainder_to_free_stake() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &400_0000000, &5_000u64);
    assert_eq!(f.client.get_free_stake(&auditor), 200_0000000);

    f.client.retire_allocation(&1u64);

    assert_eq!(f.client.get_allocation(&1u64), 0);
    assert_eq!(f.client.get_allocation_auditor(&1u64), None);
    assert_eq!(f.client.get_allocated(&auditor), 0);
    assert_eq!(f.client.get_free_stake(&auditor), 600_0000000);
    assert_eq!(f.client.get_stake(&auditor), 600_0000000);
}

#[test]
#[should_panic(expected = "allocation_still_locked")]
fn test_release_allocation_blocked_before_settlement_deadline() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &400_0000000, &5_000u64);
    f.registry.set_deadline(&1u64, &5_000u64);

    env.ledger().set_timestamp(4_999);
    f.client.release_allocation(&1u64);
}

#[test]
fn test_release_allocation_allowed_after_settlement_deadline() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &400_0000000, &5_000u64);
    f.registry.set_deadline(&1u64, &5_000u64);

    env.ledger().set_timestamp(5_000);
    f.client.release_allocation(&1u64);
    assert_eq!(f.client.get_free_stake(&auditor), 600_0000000);
    assert_eq!(f.client.get_allocation(&1u64), 0);
}

/// `release` withdraws free stake only — allocated capital cannot leave.
#[test]
fn test_release_withdraws_free_stake_only() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &600_0000000, &5_000u64);

    // Nothing free: the call is a no-op rather than a partial withdrawal.
    f.client.release(&auditor);
    assert_eq!(f.client.get_stake(&auditor), 600_0000000);
    assert_eq!(f.client.get_allocation(&1u64), 600_0000000);
}

/// A partial slash leaves the allocation alive and extends the TTL of most of
/// its entries, so it must extend every entry the eventual `release_allocation`
/// reads or removes. Otherwise the slashed allocation outlives its own
/// `AllocationUnlockAt` and the release aborts on the archived entry.
#[test]
fn test_a_partial_slash_keeps_the_release_entries_alive() {
    let env = Env::default();
    env.mock_all_auths();
    let cm = register_cm(&env);
    let registry = env.register(MockRegistry, ());
    let token = env.register(MockToken, ());
    let treasury = Address::generate(&env);
    let client = AuditorStakingClient::new(&env, &env.register(AuditorStaking, ()));
    client.initialize(&cm, &registry, &token, &100_0000000);
    let registry = MockRegistryClient::new(&env, &registry);
    let auditor = Address::generate(&env);

    env.ledger().set_sequence_number(100);
    // The token is first called at the slash, months from now.
    env.as_contract(&token, || {
        env.storage().instance().extend_ttl(KEEP_ALIVE, KEEP_ALIVE)
    });
    credit(&env, &client, &auditor, 600_0000000);
    client.allocate(&auditor, &1u64, &400_0000000, &5_000u64);
    registry.set_deadline(&1u64, &5_000u64);

    // Late in the allocation's 120-day runway, past the 60-day threshold, so
    // every bump made here really extends.
    env.ledger().set_sequence_number(100 + 100 * 17_280);
    client.slash_allocation(&1u64, &treasury, &100_0000000);

    // Past the attest-time TTL of `AllocationUnlockAt`, well inside the TTL
    // the slash gave the rest of the allocation.
    env.ledger().set_sequence_number(100 + 125 * 17_280);
    env.ledger().set_timestamp(5_000);
    client.release_allocation(&1u64);
    assert_eq!(client.get_allocation(&1u64), 0);
    assert_eq!(client.get_allocated(&auditor), 0);
    assert_eq!(client.get_stake(&auditor), 500_0000000);
}

/// A claim window with no freeze behind it (an unruled `FakeSignature` claim,
/// R3) does not move the settlement deadline. Past that deadline the
/// allocation must still stay put while the window is open, or a later fraud
/// verdict slashes an allocation that has already been freed.
#[test]
#[should_panic(expected = "claim_window_open")]
fn test_release_allocation_refuses_while_a_claim_window_is_open() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &400_0000000, &5_000u64);
    f.registry.set_deadline(&1u64, &5_000u64);
    f.cm.set_window(&1u64, &7_000u64);

    env.ledger().set_timestamp(6_000); // deadline passed, window open
    f.client.release_allocation(&1u64);
}

/// Settling a window clears it, and from then on the allocation unwinds on the
/// deadline alone.
#[test]
fn test_release_allocation_proceeds_once_the_window_is_cleared() {
    let env = Env::default();
    env.mock_all_auths();
    let f = setup(&env, 100_0000000);
    let auditor = Address::generate(&env);
    credit(&env, &f.client, &auditor, 600_0000000);
    f.client.allocate(&auditor, &1u64, &400_0000000, &5_000u64);
    f.registry.set_deadline(&1u64, &5_000u64);
    f.cm.set_window(&1u64, &7_000u64);

    env.ledger().set_timestamp(8_000); // past the deadline and the close
    assert!(f.client.try_release_allocation(&1u64).is_err());

    f.cm.set_window(&1u64, &0u64); // settled
    f.client.release_allocation(&1u64);
    assert_eq!(f.client.get_allocation(&1u64), 0);
    assert_eq!(f.client.get_free_stake(&auditor), 600_0000000);
}
