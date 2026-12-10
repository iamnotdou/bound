#![no_std]
use soroban_sdk::{
    contract, contractimpl, contracttype, token, Address, Env, IntoVal, Symbol, Vec,
};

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
    ChallengeManager,
    Token,
    // Per-certificate reserve accounting. A single vault contract serves many
    // certificates, and each certificate's money is walled off from every other
    // one: funding cert A can never back cert B, and settling against A can
    // never draw down B.
    Balance(u64),
    Locked(u64),
    /// Snapshot of the ledger time at which this certificate's reserve may be
    /// reclaimed by its operator: the latest *settlement deadline* the
    /// Registry reported at any deposit (`expires_at +
    /// CHALLENGE_WINDOW_SECONDS`, or a claim freeze then in force if that is
    /// later), not its expiry. Each deposit can only move it later.
    /// `release_to_operator` treats it as a floor and also reads the live
    /// deadline, so the later of the two applies. A proof about
    /// post-expiry activity only becomes provable after expiry; unlocking at
    /// `expires_at` would let the operator withdraw the reserve before the
    /// proof could ever be filed against it.
    UnlockAt(u64),
}

#[contract]
pub struct ReserveVault;

#[contractimpl]
impl ReserveVault {
    pub fn initialize(env: Env, registry: Address, challenge_manager: Address, token: Address) {
        if env.storage().instance().has(&DataKey::Registry) {
            panic!("already_initialized");
        }
        // The vault owns no operator of its own. Every certificate names its own
        // operator in the Registry, and that is the only address allowed to fund
        // or reclaim that certificate's reserve.
        env.storage().instance().set(&DataKey::Registry, &registry);
        env.storage()
            .instance()
            .set(&DataKey::ChallengeManager, &challenge_manager);
        env.storage().instance().set(&DataKey::Token, &token);
        Self::bump_instance(&env);
    }

    pub fn deposit(env: Env, cert_id: u64, amount: i128) {
        if amount <= 0 {
            panic!("invalid_amount");
        }

        // Authenticate against *this certificate's* operator, read live from the
        // Registry. Any operator can fund their own certificate; nobody can fund
        // somebody else's.
        let operator = Self::cert_operator(&env, cert_id);
        operator.require_auth();

        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &operator,
            &env.current_contract_address(),
            &amount,
        );

        let balance = Self::balance_of(&env, cert_id)
            .checked_add(amount)
            .expect("reserve_overflow");
        Self::set_balance(&env, cert_id, balance);

        // Reserve stays locked until the certificate's challenge window closes.
        env.storage()
            .persistent()
            .set(&DataKey::Locked(cert_id), &true);
        // The snapshot only ever moves later. A deposit made while a claim
        // freeze held the deadline late keeps that deadline as the floor; a
        // later top-up after the freeze lifts must not pull it back.
        let previous: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::UnlockAt(cert_id))
            .unwrap_or(0);
        let live = Self::cert_settlement_deadline(&env, cert_id);
        let unlock_at = if previous > live { previous } else { live };
        env.storage()
            .persistent()
            .set(&DataKey::UnlockAt(cert_id), &unlock_at);

        // The lock and its deadline must stay readable for at least as long as
        // the balance they guard: an archived `UnlockAt` would abort every
        // later `release_to_operator`, stranding the reserve until the entry is
        // restored.
        Self::bump(&env, &DataKey::Locked(cert_id));
        Self::bump(&env, &DataKey::UnlockAt(cert_id));
    }

    pub fn get_balance(env: Env, cert_id: u64) -> i128 {
        Self::balance_of(&env, cert_id)
    }

    pub fn is_locked(env: Env, cert_id: u64) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::Locked(cert_id))
            .unwrap_or(false)
    }

    pub fn get_unlock_at(env: Env, cert_id: u64) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::UnlockAt(cert_id))
            .unwrap_or(0)
    }

    /// Only the ChallengeManager can call this — it pays out of the reserve of
    /// the certificate under challenge, and no other.
    ///
    /// Every settlement draw on the reserve runs through here: the victim's
    /// compensation, the challenger's fee, and whatever part of either pot was
    /// not handed out, which goes to the treasury. All are drawn from **the
    /// operator's own reserve for this certificate**, which is what makes
    /// self-dealing a wash — a
    /// colluding operator paying its own colluding "victim" is moving money
    /// from its left pocket to its right.
    pub fn pay_from_reserve(env: Env, cert_id: u64, to: Address, amount: i128) {
        let cm: Address = env
            .storage()
            .instance()
            .get(&DataKey::ChallengeManager)
            .unwrap();
        cm.require_auth();

        if amount <= 0 {
            panic!("invalid_amount");
        }

        let balance = Self::balance_of(&env, cert_id);
        if amount > balance {
            panic!("insufficient_reserve");
        }

        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &env.current_contract_address(),
            &to,
            &amount,
        );

        Self::set_balance(&env, cert_id, balance - amount);
        // The balance just had its TTL extended, so the entries the eventual
        // `release_to_operator` reads and writes must keep pace with it, or a
        // partly paid reserve outlives its own `UnlockAt` and the release
        // aborts on the archived entry. `balance > 0` here means a deposit
        // wrote both.
        Self::bump(&env, &DataKey::Locked(cert_id));
        Self::bump(&env, &DataKey::UnlockAt(cert_id));
    }

    /// Operator reclaims this certificate's reserve only after its challenge
    /// window has closed — `expires_at + CHALLENGE_WINDOW_SECONDS`, not `expires_at`.
    pub fn release_to_operator(env: Env, cert_id: u64) {
        let operator = Self::cert_operator(&env, cert_id);
        operator.require_auth();

        // The deposit-time snapshot is a floor, not the answer. DESIGN-V2 §1
        // lets an open claim window push the certificate's settlement deadline
        // out past `expires_at + CHALLENGE_WINDOW_SECONDS`, and a snapshot taken when
        // the reserve was funded cannot know about a window opened later. So
        // the live deadline is read every time and the later of the two wins:
        // the operator cannot withdraw the collateral that a live window is
        // about to settle against.
        let snapshot: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::UnlockAt(cert_id))
            .unwrap_or(0);
        let live = Self::cert_settlement_deadline(&env, cert_id);
        let unlock_at = if snapshot > live { snapshot } else { live };
        if env.ledger().timestamp() < unlock_at {
            panic!("reserve_still_locked");
        }

        let balance = Self::balance_of(&env, cert_id);
        if balance == 0 {
            return;
        }

        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &env.current_contract_address(),
            &operator,
            &balance,
        );

        Self::set_balance(&env, cert_id, 0);
        env.storage()
            .persistent()
            .set(&DataKey::Locked(cert_id), &false);
        Self::bump(&env, &DataKey::Locked(cert_id));
        Self::bump(&env, &DataKey::UnlockAt(cert_id));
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

    fn balance_of(env: &Env, cert_id: u64) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::Balance(cert_id))
            .unwrap_or(0)
    }

    /// Every path that moves this certificate's reserve goes through here, so
    /// it is also the one place the balance entry's TTL needs bumping.
    fn set_balance(env: &Env, cert_id: u64, amount: i128) {
        env.storage()
            .persistent()
            .set(&DataKey::Balance(cert_id), &amount);
        Self::bump_instance(env);
        Self::bump(env, &DataKey::Balance(cert_id));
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

    /// The Registry owns the challenge window, so both the reserve here and the
    /// auditor's allocation in AuditorStaking unlock against the same live
    /// deadline. Each also keeps its own snapshot as a floor, and this one is
    /// raised at every deposit and never lowered: a reserve topped up while a
    /// claim window was open stays locked until that window's close even after
    /// the freeze lifts.
    fn cert_settlement_deadline(env: &Env, cert_id: u64) -> u64 {
        env.invoke_contract(
            &Self::registry(env),
            &Symbol::new(env, "get_cert_settlement_deadline"),
            Vec::from_array(env, [cert_id.into_val(env)]),
        )
    }
}

#[cfg(test)]
mod mock_registry {
    use soroban_sdk::{contract, contractimpl, contracttype, Address, Env};

    #[contracttype]
    pub enum MockKey {
        Operator(u64),
        ExpiresAt(u64),
    }

    /// Far longer than the vault's own 120-day runway, and under the test
    /// host's `max_entry_ttl`.
    pub const KEEP_ALIVE: u32 = 3_000_000;

    #[contract]
    pub struct MockRegistry;

    #[contractimpl]
    impl MockRegistry {
        pub fn set_cert(env: Env, cert_id: u64, operator: Address, expires_at: u64) {
            env.storage()
                .persistent()
                .set(&MockKey::Operator(cert_id), &operator);
            env.storage()
                .persistent()
                .set(&MockKey::ExpiresAt(cert_id), &expires_at);
            // Keep the mock itself alive across the long ledger jumps the TTL
            // tests make, so only the vault's own entries can archive.
            env.storage().instance().extend_ttl(KEEP_ALIVE, KEEP_ALIVE);
            env.storage().persistent().extend_ttl(
                &MockKey::Operator(cert_id),
                KEEP_ALIVE,
                KEEP_ALIVE,
            );
            env.storage().persistent().extend_ttl(
                &MockKey::ExpiresAt(cert_id),
                KEEP_ALIVE,
                KEEP_ALIVE,
            );
        }

        pub fn get_cert_operator(env: Env, cert_id: u64) -> Address {
            env.storage()
                .persistent()
                .get(&MockKey::Operator(cert_id))
                .expect("certificate_not_found")
        }

        pub fn get_cert_settlement_deadline(env: Env, cert_id: u64) -> u64 {
            env.storage()
                .persistent()
                .get(&MockKey::ExpiresAt(cert_id))
                .expect("certificate_not_found")
        }
    }
}

/// A token whose `transfer` moves nothing. The vault's own accounting is what
/// these tests are about; custody runs against a real Stellar Asset Contract in
/// the integration harness. A real SAC here would archive its own entries
/// across the multi-month ledger jumps the TTL tests make.
#[cfg(test)]
mod mock_token {
    use super::mock_registry::KEEP_ALIVE;
    use soroban_sdk::{contract, contractimpl, Address, Env};

    #[contract]
    pub struct MockToken;

    #[contractimpl]
    impl MockToken {
        pub fn transfer(env: Env, _from: Address, _to: Address, _amount: i128) {
            env.storage().instance().extend_ttl(KEEP_ALIVE, KEEP_ALIVE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock_registry::{MockRegistry, MockRegistryClient};
    use super::mock_token::MockToken;
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, Ledger as _},
        Env,
    };

    fn setup(env: &Env) -> (ReserveVaultClient<'_>, MockRegistryClient<'_>, Address) {
        let cm = Address::generate(env);
        let token = Address::generate(env);
        let registry_id = env.register(MockRegistry, ());
        let contract_id = env.register(ReserveVault, ());
        let client = ReserveVaultClient::new(env, &contract_id);
        client.initialize(&registry_id, &cm, &token);
        (client, MockRegistryClient::new(env, &registry_id), cm)
    }

    #[test]
    fn test_balance_starts_at_zero_per_certificate() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _registry, _cm) = setup(&env);

        // Note: actual token transfer tested in integration tests.
        // Nothing is deposited here; this only checks the defaults an
        // unfunded certificate reads back: zero balance, not locked.
        assert_eq!(client.get_balance(&1u64), 0);
        assert_eq!(client.get_balance(&2u64), 0);
        assert!(!client.is_locked(&1u64));
    }

    #[test]
    #[should_panic(expected = "already_initialized")]
    fn test_double_initialize_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, _registry, cm) = setup(&env);

        let token = Address::generate(&env);
        client.initialize(&cm, &cm, &token); // should panic
    }

    #[test]
    #[should_panic(expected = "reserve_still_locked")]
    fn test_release_to_operator_before_unlock_panics() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, registry, _cm) = setup(&env);

        let operator = Address::generate(&env);
        registry.set_cert(&1u64, &operator, &5000u64);

        env.ledger().set_timestamp(1000); // before unlock_at — still locked
        client.release_to_operator(&1u64); // should panic
    }

    /// Vault wired to a no-op token, so deposit / pay / release can run.
    fn setup_funded(env: &Env) -> (ReserveVaultClient<'_>, MockRegistryClient<'_>) {
        let cm = Address::generate(env);
        let token = env.register(MockToken, ());
        let registry_id = env.register(MockRegistry, ());
        let contract_id = env.register(ReserveVault, ());
        let client = ReserveVaultClient::new(env, &contract_id);
        client.initialize(&registry_id, &cm, &token);
        (client, MockRegistryClient::new(env, &registry_id))
    }

    /// A deposit made while a claim freeze held the settlement deadline late
    /// leaves that later deadline as the floor. Once the freeze lifts and the
    /// live deadline drops back, a further deposit must not pull the floor
    /// earlier with it.
    #[test]
    fn test_a_later_deposit_never_moves_the_unlock_snapshot_earlier() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, registry) = setup_funded(&env);
        let operator = Address::generate(&env);

        registry.set_cert(&1u64, &operator, &9_000u64); // freeze in force
        client.deposit(&1u64, &100);
        assert_eq!(client.get_unlock_at(&1u64), 9_000);

        registry.set_cert(&1u64, &operator, &5_000u64); // freeze lifted
        client.deposit(&1u64, &1);
        assert_eq!(client.get_unlock_at(&1u64), 9_000);

        // The floor is enforced, not just recorded.
        env.ledger().set_timestamp(5_000);
        assert!(client.try_release_to_operator(&1u64).is_err());
        env.ledger().set_timestamp(9_000);
        client.release_to_operator(&1u64);
        assert_eq!(client.get_balance(&1u64), 0);
    }

    /// A settlement draw keeps the reserve alive, so it must keep alive every
    /// per-certificate entry the eventual `release_to_operator` reads or
    /// writes, not just the balance. Otherwise a partly paid reserve outlives
    /// its own `UnlockAt` and the release aborts on the archived entry.
    #[test]
    fn test_a_partial_payout_keeps_the_release_entries_alive() {
        let env = Env::default();
        env.mock_all_auths();
        let (client, registry) = setup_funded(&env);
        let operator = Address::generate(&env);
        let victim = Address::generate(&env);

        env.ledger().set_sequence_number(100);
        registry.set_cert(&1u64, &operator, &5_000u64);
        client.deposit(&1u64, &100);

        // Late in the deposit's 120-day runway, past the 60-day threshold, so
        // every bump made here really extends.
        env.ledger().set_sequence_number(100 + 100 * 17_280);
        client.pay_from_reserve(&1u64, &victim, &40);

        // Past the deposit-time TTL of `Locked` / `UnlockAt`, well inside the
        // TTL the payout gave the balance.
        env.ledger().set_sequence_number(100 + 125 * 17_280);
        env.ledger().set_timestamp(5_000);
        client.release_to_operator(&1u64);
        assert_eq!(client.get_balance(&1u64), 0);
        assert!(!client.is_locked(&1u64));
    }
}
