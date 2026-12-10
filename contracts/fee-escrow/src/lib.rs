#![no_std]
use soroban_sdk::{contract, contractimpl, contracttype, token, Address, Env};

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
    ChallengeManager,
    Token,
    Operator,
    Auditor,
    Amount,
    Released,
}

#[contract]
pub struct FeeEscrow;

#[contractimpl]
impl FeeEscrow {
    /// Defect L2. Bump the instance entry (which carries the contract's own
    /// code reference) so the contract cannot archive out from under its users.
    /// Every entry this contract owns lives in instance storage, so this one
    /// helper is the whole TTL story here — there is no persistent key to
    /// extend.
    fn bump_instance(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    pub fn initialize(env: Env, challenge_manager: Address, token: Address) {
        if env.storage().instance().has(&DataKey::ChallengeManager) {
            panic!("already_initialized");
        }
        env.storage()
            .instance()
            .set(&DataKey::ChallengeManager, &challenge_manager);
        env.storage().instance().set(&DataKey::Token, &token);
        env.storage().instance().set(&DataKey::Released, &false);
        env.storage().instance().set(&DataKey::Amount, &0i128);
        Self::bump_instance(&env);
    }

    // Operator deposits audit fee, specifies which auditor will receive it.
    // There is one slot per contract: each call overwrites the stored operator,
    // auditor and amount (it does not add to them), and any address can call
    // it as its own operator.
    pub fn deposit(env: Env, operator: Address, auditor: Address, amount: i128) {
        operator.require_auth();

        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &operator,
            &env.current_contract_address(),
            &amount,
        );

        env.storage().instance().set(&DataKey::Operator, &operator);
        env.storage().instance().set(&DataKey::Auditor, &auditor);
        env.storage().instance().set(&DataKey::Amount, &amount);
        Self::bump_instance(&env);
    }

    // The auditor named by the latest deposit collects the fee. Nothing checks
    // attestation, timing or open challenges. `Released` is never reset, so
    // after one release no later deposit can be released.
    pub fn release_to_auditor(env: Env) {
        let auditor: Address = env.storage().instance().get(&DataKey::Auditor).unwrap();
        auditor.require_auth();

        let released: bool = env.storage().instance().get(&DataKey::Released).unwrap();
        if released {
            panic!("already_released");
        }

        let amount: i128 = env.storage().instance().get(&DataKey::Amount).unwrap();
        if amount == 0 {
            panic!("no_deposit");
        }

        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &env.current_contract_address(),
            &auditor,
            &amount,
        );

        env.storage().instance().set(&DataKey::Released, &true);
        env.storage().instance().set(&DataKey::Amount, &0i128);
        Self::bump_instance(&env);
    }

    // Only the ChallengeManager may slash the fee to the challenger. It never
    // does: `ChallengeManager::settle_fraud` does not call it.
    pub fn slash_to_challenger(env: Env, challenger: Address) {
        let cm: Address = env
            .storage()
            .instance()
            .get(&DataKey::ChallengeManager)
            .unwrap();
        cm.require_auth();

        let amount: i128 = env.storage().instance().get(&DataKey::Amount).unwrap();
        if amount == 0 {
            return;
        }

        let token_addr: Address = env.storage().instance().get(&DataKey::Token).unwrap();
        token::Client::new(&env, &token_addr).transfer(
            &env.current_contract_address(),
            &challenger,
            &amount,
        );

        env.storage().instance().set(&DataKey::Amount, &0i128);
        Self::bump_instance(&env);
    }

    pub fn get_amount(env: Env) -> i128 {
        env.storage().instance().get(&DataKey::Amount).unwrap_or(0)
    }

    pub fn is_released(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Released)
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{testutils::Address as _, Env};

    #[test]
    #[should_panic(expected = "already_released")]
    fn test_double_release_panics() {
        let env = Env::default();
        env.mock_all_auths();

        let cm = Address::generate(&env);
        let token = Address::generate(&env);
        let auditor = Address::generate(&env);

        let contract_id = env.register(FeeEscrow, ());
        let client = FeeEscrowClient::new(&env, &contract_id);
        client.initialize(&cm, &token);

        // Set `Released` directly, with a non-zero amount. (A real release
        // also zeroes the amount; the `Released` check fires first either way.)
        env.as_contract(&contract_id, || {
            env.storage().instance().set(&DataKey::Auditor, &auditor);
            env.storage()
                .instance()
                .set(&DataKey::Amount, &500_0000000i128);
            env.storage().instance().set(&DataKey::Released, &true); // already released
        });

        client.release_to_auditor(); // should panic: already_released
    }

    #[test]
    #[should_panic(expected = "no_deposit")]
    fn test_release_without_deposit_panics() {
        let env = Env::default();
        env.mock_all_auths();

        let cm = Address::generate(&env);
        let token = Address::generate(&env);
        let auditor = Address::generate(&env);

        let contract_id = env.register(FeeEscrow, ());
        let client = FeeEscrowClient::new(&env, &contract_id);
        client.initialize(&cm, &token);

        // Set auditor but leave the amount at 0 — the state a zero-amount
        // deposit leaves. Before any deposit at all `Auditor` is unset, and
        // release fails on that read instead of reaching `no_deposit`.
        env.as_contract(&contract_id, || {
            env.storage().instance().set(&DataKey::Auditor, &auditor);
        });

        client.release_to_auditor(); // should panic: no_deposit
    }
}
