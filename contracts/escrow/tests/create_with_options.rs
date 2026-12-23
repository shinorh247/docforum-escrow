// Phase E5 tests (issue #292) — one options-struct creation entry point for
// every opt-in combination.
//
// Design under test: `create_escrow_with_options(payer, payee, token, amount,
// condition_ref, opts: EscrowOptions)` routes every combination of
// releasers/threshold, refund_after, release_not_before, notify_payee,
// requires_acceptance, refund_to and the fee pair through `create_escrow_inner`,
// so the validations run once in the existing order. The point of the issue is
// combinations the legacy entry points cannot express at all:
//   - fee + quorum
//   - acceptance + fee
//   - acceptance + release_not_before
//   - notify_payee + acceptance
//
// Every legacy rejection must still fire on the new path with the same error
// code, and every valid combination must create and settle correctly.

use docforum_escrow::{
    Error, EscrowContract, EscrowContractClient, EscrowOptions, EscrowStatus, MAX_FEE_BPS,
    MAX_RELEASERS,
};
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype,
    testutils::{Address as _, Ledger as _},
    token::{StellarAssetClient, TokenClient},
    Address, Env, String, Vec,
};

const CREATED_AT: u64 = 1_000;
const AMOUNT: i128 = 1_000;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
enum CallbackError {
    Rejected = 1,
}

#[contracttype]
#[derive(Clone)]
enum CallbackKey {
    LastAmount,
}

#[contract]
struct RecordingPayee;

#[contractimpl]
impl RecordingPayee {
    pub fn last_amount(env: Env) -> i128 {
        env.storage()
            .instance()
            .get(&CallbackKey::LastAmount)
            .unwrap_or(0)
    }

    #[allow(clippy::unnecessary_wraps)]
    pub fn on_escrow_released(env: Env, _escrow_id: u64, amount: i128) -> Result<(), CallbackError> {
        env.storage()
            .instance()
            .set(&CallbackKey::LastAmount, &amount);
        Ok(())
    }
}

fn setup<'a>(env: &Env) -> (Address, TokenClient<'a>, StellarAssetClient<'a>) {
    let admin = Address::generate(env);
    let contract_id = env.register_stellar_asset_contract_v2(admin);
    let token = TokenClient::new(env, &contract_id.address());
    let asset = StellarAssetClient::new(env, &contract_id.address());
    (contract_id.address(), token, asset)
}

fn deploy(env: &Env) -> (Address, EscrowContractClient<'_>) {
    let contract_id = env.register(
        EscrowContract,
        (Vec::<Address>::new(env), Address::generate(env)),
    );
    (
        contract_id.clone(),
        EscrowContractClient::new(env, &contract_id),
    )
}

/// A single-releaser options struct with every opt-in off — the common base.
fn base_opts(env: &Env, releaser: &Address) -> EscrowOptions {
    let mut releasers = Vec::new(env);
    releasers.push_back(releaser.clone());
    EscrowOptions {
        releasers,
        threshold: 1,
        refund_after: None,
        release_not_before: None,
        notify_payee: false,
        requires_acceptance: false,
        refund_to: None,
        fee_recipient: None,
        fee_bps: None,
    }
}

fn ten_releasers(env: &Env) -> Vec<Address> {
    let mut set = Vec::new(env);
    for _ in 0..MAX_RELEASERS {
        set.push_back(Address::generate(env));
    }
    set
}

// --- a plain options escrow behaves like create_escrow ---

#[test]
fn plain_options_escrow_creates_and_releases() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (contract_id, client) = deploy(&env);

    let id = client.create_escrow_with_options(
        &payer,
        &payee,
        &token_id,
        &AMOUNT,
        &String::from_str(&env, "opts-plain"),
        &base_opts(&env, &releaser),
    );
    assert_eq!(id, 0);
    assert_eq!(client.get_status(&id), EscrowStatus::Funded);
    assert_eq!(token.balance(&payer), 0);
    assert_eq!(token.balance(&contract_id), AMOUNT);

    client.release(&id, &releaser);
    assert_eq!(client.get_status(&id), EscrowStatus::Released);
    assert_eq!(token.balance(&payee), AMOUNT);
}

// --- combinations no legacy entry point can express ---

#[test]
fn fee_plus_quorum_creates_and_releases_with_fee() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let fee_recipient = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let releasers = ten_releasers(&env);
    let approvers = releasers.slice(0..3);
    let opts = EscrowOptions {
        releasers,
        threshold: 3,
        refund_after: None,
        release_not_before: None,
        notify_payee: false,
        requires_acceptance: false,
        refund_to: None,
        fee_recipient: Some(fee_recipient.clone()),
        fee_bps: Some(MAX_FEE_BPS),
    };

    let id = client.create_escrow_with_options(
        &payer,
        &payee,
        &token_id,
        &AMOUNT,
        &String::from_str(&env, "fee-quorum"),
        &opts,
    );
    assert_eq!(client.get_status(&id), EscrowStatus::Funded);

    client.release_with_approvals(&id, &approvers);
    // 10 % fee, 90 % to the payee.
    let expected_fee = AMOUNT * i128::from(MAX_FEE_BPS) / 10_000;
    assert_eq!(token.balance(&fee_recipient), expected_fee);
    assert_eq!(token.balance(&payee), AMOUNT - expected_fee);
}

#[test]
fn acceptance_plus_fee_requires_accept_then_releases_with_fee() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    let fee_recipient = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let opts = EscrowOptions {
        requires_acceptance: true,
        fee_recipient: Some(fee_recipient.clone()),
        fee_bps: Some(MAX_FEE_BPS),
        ..base_opts(&env, &releaser)
    };

    let id = client.create_escrow_with_options(
        &payer,
        &payee,
        &token_id,
        &AMOUNT,
        &String::from_str(&env, "accept-fee"),
        &opts,
    );

    // Release before acceptance is rejected.
    assert_eq!(
        client.try_release(&id, &releaser),
        Err(Ok(Error::AcceptanceRequired))
    );

    client.accept(&id, &payee);
    client.release(&id, &releaser);

    let expected_fee = AMOUNT * i128::from(MAX_FEE_BPS) / 10_000;
    assert_eq!(token.balance(&fee_recipient), expected_fee);
    assert_eq!(token.balance(&payee), AMOUNT - expected_fee);
}

#[test]
fn acceptance_plus_release_not_before_enforces_both_gates() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let release_not_before = CREATED_AT + 100;
    let opts = EscrowOptions {
        requires_acceptance: true,
        release_not_before: Some(release_not_before),
        ..base_opts(&env, &releaser)
    };

    let id = client.create_escrow_with_options(
        &payer,
        &payee,
        &token_id,
        &AMOUNT,
        &String::from_str(&env, "accept-time"),
        &opts,
    );

    // Accepted but too early: time lock wins.
    client.accept(&id, &payee);
    assert_eq!(
        client.try_release(&id, &releaser),
        Err(Ok(Error::ReleaseTooEarly))
    );

    env.ledger().set_timestamp(release_not_before);
    client.release(&id, &releaser);
    assert_eq!(client.get_status(&id), EscrowStatus::Released);
}

#[test]
fn notify_payee_plus_acceptance_invokes_callback_after_accept() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = env.register(RecordingPayee, ());
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let opts = EscrowOptions {
        notify_payee: true,
        requires_acceptance: true,
        ..base_opts(&env, &releaser)
    };

    let id = client.create_escrow_with_options(
        &payer,
        &payee,
        &token_id,
        &AMOUNT,
        &String::from_str(&env, "notify-accept"),
        &opts,
    );

    client.accept(&id, &payee);
    client.release(&id, &releaser);

    let recorded = RecordingPayeeClient::new(&env, &payee).last_amount();
    assert_eq!(recorded, AMOUNT);
}

// --- rejections: every legacy error code must still fire ---

#[test]
fn rejects_release_not_before_after_refund_after() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let refund_after = CREATED_AT + 50;
    let opts = EscrowOptions {
        refund_after: Some(refund_after),
        release_not_before: Some(refund_after + 1),
        ..base_opts(&env, &releaser)
    };

    assert_eq!(
        client.try_create_escrow_with_options(
            &payer,
            &payee,
            &token_id,
            &AMOUNT,
            &String::from_str(&env, "bad-order"),
            &opts,
        ),
        Err(Ok(Error::InvalidReleaseNotBefore))
    );
}

#[test]
fn rejects_zero_threshold() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let opts = EscrowOptions {
        threshold: 0,
        ..base_opts(&env, &releaser)
    };

    assert_eq!(
        client.try_create_escrow_with_options(
            &payer,
            &payee,
            &token_id,
            &AMOUNT,
            &String::from_str(&env, "zero-threshold"),
            &opts,
        ),
        Err(Ok(Error::InvalidThreshold))
    );
}

#[test]
fn rejects_duplicate_releasers() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let mut releasers = Vec::new(&env);
    releasers.push_back(releaser.clone());
    releasers.push_back(releaser.clone());
    let opts = EscrowOptions {
        releasers,
        threshold: 1,
        ..base_opts(&env, &releaser)
    };

    assert_eq!(
        client.try_create_escrow_with_options(
            &payer,
            &payee,
            &token_id,
            &AMOUNT,
            &String::from_str(&env, "dup-releaser"),
            &opts,
        ),
        Err(Ok(Error::DuplicateReleaser))
    );
}

#[test]
fn rejects_fee_bps_without_recipient() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let opts = EscrowOptions {
        fee_recipient: None,
        fee_bps: Some(MAX_FEE_BPS),
        ..base_opts(&env, &releaser)
    };

    assert_eq!(
        client.try_create_escrow_with_options(
            &payer,
            &payee,
            &token_id,
            &AMOUNT,
            &String::from_str(&env, "bps-no-recipient"),
            &opts,
        ),
        Err(Ok(Error::InvalidFee))
    );
}

#[test]
fn rejects_fee_above_cap() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    let fee_recipient = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let opts = EscrowOptions {
        fee_recipient: Some(fee_recipient),
        fee_bps: Some(MAX_FEE_BPS + 1),
        ..base_opts(&env, &releaser)
    };

    assert_eq!(
        client.try_create_escrow_with_options(
            &payer,
            &payee,
            &token_id,
            &AMOUNT,
            &String::from_str(&env, "fee-over-cap"),
            &opts,
        ),
        Err(Ok(Error::InvalidFee))
    );
}

#[test]
fn rejects_refund_to_equal_to_contract() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (contract_id, client) = deploy(&env);

    let opts = EscrowOptions {
        refund_to: Some(contract_id),
        ..base_opts(&env, &releaser)
    };

    assert_eq!(
        client.try_create_escrow_with_options(
            &payer,
            &payee,
            &token_id,
            &AMOUNT,
            &String::from_str(&env, "refund-self"),
            &opts,
        ),
        Err(Ok(Error::InvalidRefundTo))
    );
}

#[test]
fn rejects_non_positive_amount() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    assert_eq!(
        client.try_create_escrow_with_options(
            &payer,
            &payee,
            &token_id,
            &0,
            &String::from_str(&env, "zero-amount"),
            &base_opts(&env, &releaser),
        ),
        Err(Ok(Error::InvalidAmount))
    );
}

#[test]
fn rejects_oversized_condition_ref() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, _token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let too_long = String::from_str(&env, &"x".repeat(65));
    assert_eq!(
        client.try_create_escrow_with_options(
            &payer,
            &payee,
            &token_id,
            &AMOUNT,
            &too_long,
            &base_opts(&env, &releaser),
        ),
        Err(Ok(Error::ConditionRefTooLong))
    );
}

// --- refund_to and refund behaviour through the options path ---

#[test]
fn refund_to_is_respected_on_refund() {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(CREATED_AT);

    let (token_id, token, asset) = setup(&env);
    let payer = Address::generate(&env);
    let payee = Address::generate(&env);
    let releaser = Address::generate(&env);
    let refund_to = Address::generate(&env);
    asset.mint(&payer, &AMOUNT);

    let (_contract_id, client) = deploy(&env);

    let opts = EscrowOptions {
        refund_to: Some(refund_to.clone()),
        ..base_opts(&env, &releaser)
    };

    let id = client.create_escrow_with_options(
        &payer,
        &payee,
        &token_id,
        &AMOUNT,
        &String::from_str(&env, "refund-to"),
        &opts,
    );

    client.refund(&id, &releaser);
    assert_eq!(token.balance(&refund_to), AMOUNT);
    assert_eq!(token.balance(&payer), 0);
}
