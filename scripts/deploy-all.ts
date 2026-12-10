// Build, deploy, and wire up all 7 Bound Protocol contracts to Stellar testnet.
//
//   pnpm deploy   (→ ts-node --project scripts/tsconfig.json scripts/deploy-all.ts)
//
// Dependency note: the contracts reference each other (ReserveVault, AuditorStaking
// and Registry all need the ChallengeManager address; ChallengeManager needs all
// the others). `initialize` only stores addresses — it makes no cross-contract
// calls — so we deploy them all first, then initialize once every address is known.
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";
import { existsSync, writeFileSync } from "node:fs";
import {
  readEnv,
  writeEnvValues,
  deploy,
  initialize,
  invoke,
  usdc,
  assetLine,
  NETWORK,
  ENV_PATH,
  AMOUNT_SCALE,
} from "./lib";
import { serializeDeployment, type NetworkName } from "@bound/sdk";

const ROOT = resolve(__dirname, "..");
const WASM_DIR = resolve(ROOT, "target", "wasm32v1-none", "release");
const DEPLOYMENTS_DIR = resolve(ROOT, "deployments");

/**
 * Which deployment this run writes. `NETWORK` is the Stellar CLI's `--network`
 * flag and stays `testnet` for both; the label is the deployment's own name.
 */
const LABEL = process.env.BOUND_DEPLOYMENT_LABEL ?? NETWORK;

/** Current HEAD — recorded as deploy provenance in deployments/<network>.json. */
function gitHead(): string {
  return execFileSync("git", ["rev-parse", "HEAD"], {
    cwd: ROOT,
    encoding: "utf8",
  }).trim();
}

// contract → wasm filename (cargo replaces '-' with '_')
const WASM = {
  reserve_vault: "reserve_vault.wasm",
  auditor_staking: "auditor_staking.wasm",
  fee_escrow: "fee_escrow.wasm",
  challenge_manager: "challenge_manager.wasm",
  registry: "registry.wasm",
  payment_router: "payment_router.wasm",
  premium_vault: "premium_vault.wasm",
} as const;

// Economic parameters
const AUDITOR_MIN_STAKE = usdc(500 * AMOUNT_SCALE); // min stake to be a registered auditor
const CHALLENGE_MIN_BOND = usdc(100 * AMOUNT_SCALE); // min bond to open a challenge
// Coverage pricing. Deliberately simple and transparent — DESIGN-V2 §10 rules
// out actuarial models and external underwriters, so the premium is
// `bound * rate * duration` annualised and nothing more.
const PREMIUM_RATE_BPS = "200"; // 2% of the bound per year
const PREMIUM_FEE_BPS = "1000"; // 10% of each premium is the protocol's
// Reserve and allocation unlock per certificate now, derived from the
// certificate's own expiry plus Registry::CHALLENGE_WINDOW_SECONDS, so the
// deploy script no longer sets a global lock.

function buildWasm(): void {
  console.log("Building contracts (release wasm)…");
  // `stellar contract build`, not a raw `cargo build`. It targets wasm32v1-none,
  // which is the Soroban target. Building for wasm32-unknown-unknown with any
  // modern Rust emits the reference-types proposal, which the Soroban host
  // rejects at upload with a bare `Error(WasmVm, InvalidAction)` — a failure
  // that only appears at deploy time, long after every test has passed.
  execFileSync("stellar", ["contract", "build"], { cwd: ROOT, stdio: "inherit" });
}

function wasmPath(file: string): string {
  const p = resolve(WASM_DIR, file);
  if (!existsSync(p)) throw new Error(`wasm not found: ${p} — did the build succeed?`);
  return p;
}

function main() {
  const env = readEnv();
  const operatorSecret = env.OPERATOR_SECRET;
  const operatorAddr = env.OPERATOR_ADDRESS;
  const usdcAddr = env.USDC_ADDRESS;
  const arbiterSecret = env.ARBITER_SECRET;
  const arbiterAddr = env.ARBITER_ADDRESS;
  const treasuryAddr = env.TREASURY_ADDRESS;

  for (const [k, v] of Object.entries({
    OPERATOR_SECRET: operatorSecret,
    OPERATOR_ADDRESS: operatorAddr,
    USDC_ADDRESS: usdcAddr,
    ARBITER_SECRET: arbiterSecret,
    ARBITER_ADDRESS: arbiterAddr,
    TREASURY_ADDRESS: treasuryAddr,
  })) {
    if (!v) throw new Error(`missing ${k} in .env.testnet — run \`pnpm setup\` first`);
  }

  // The arbiter names the victims an auditor's slash can be paid to, and the
  // treasury receives whatever is left. If either were the operator, the
  // operator could uphold a claim against its own certificate and collect its
  // auditor's stake. The ChallengeManager itself refuses arbiter == treasury;
  // independence from the operator can only be checked here.
  if (arbiterAddr === operatorAddr) throw new Error("ARBITER_ADDRESS must not be the operator");
  if (treasuryAddr === operatorAddr) throw new Error("TREASURY_ADDRESS must not be the operator");
  if (arbiterAddr === treasuryAddr) throw new Error("ARBITER_ADDRESS must not be the treasury");

  buildWasm();

  // --- Phase A: deploy them all, collect addresses ---
  console.log("\nDeploying contracts…");
  const addr = {
    reserve_vault: deploy(wasmPath(WASM.reserve_vault), operatorSecret),
    auditor_staking: deploy(wasmPath(WASM.auditor_staking), operatorSecret),
    fee_escrow: deploy(wasmPath(WASM.fee_escrow), operatorSecret),
    challenge_manager: deploy(wasmPath(WASM.challenge_manager), operatorSecret),
    registry: deploy(wasmPath(WASM.registry), operatorSecret),
    payment_router: deploy(wasmPath(WASM.payment_router), operatorSecret),
    premium_vault: deploy(wasmPath(WASM.premium_vault), operatorSecret),
  };
  for (const [name, id] of Object.entries(addr)) console.log(`  ${name.padEnd(18)} ${id}`);

  // Persist immediately so a failed init step doesn't lose deployed addresses.
  writeEnvValues({
    RESERVE_VAULT_ADDRESS: addr.reserve_vault,
    AUDITOR_STAKING_ADDRESS: addr.auditor_staking,
    FEE_ESCROW_ADDRESS: addr.fee_escrow,
    CHALLENGE_MANAGER_ADDRESS: addr.challenge_manager,
    REGISTRY_ADDRESS: addr.registry,
    PAYMENT_ROUTER_ADDRESS: addr.payment_router,
    PREMIUM_VAULT_ADDRESS: addr.premium_vault,
  });

  // Output of record: committed deployment data. .env.testnet still gets the
  // same addresses (above) for local secrets workflows; this file is what the
  // app and the SDK will read after step 3.3.
  const deploymentPath = resolve(DEPLOYMENTS_DIR, `${LABEL}.json`);
  writeFileSync(
    deploymentPath,
    // The record names itself after the label, not after the CLI's network
    // flag: both deployments live on testnet, and the name is what tells them
    // apart. Cast because the record is always written before `deployments.ts`
    // learns the name — that is the order the two steps can happen in, and the
    // type is what makes the second step impossible to forget.
    serializeDeployment({
      network: LABEL as NetworkName,
      networkPassphrase: env.STELLAR_NETWORK_PASSPHRASE ?? "Test SDF Network ; September 2015",
      rpcUrl: env.STELLAR_RPC_URL ?? "https://soroban-testnet.stellar.org",
      horizonUrl: env.STELLAR_HORIZON_URL ?? "https://horizon-testnet.stellar.org",
      deployedAt: new Date().toISOString(),
      deployCommit: gitHead(),
      // Public G... key used as the RPC simulation source — not a secret.
      readSource: operatorAddr,
      // Read off the token rather than assumed to be the operator: on the
      // anchor deployment it is the anchor, and the deploy script is the last
      // place that still knows for certain.
      usdcIssuer: assetLine(usdcAddr, operatorSecret).split(":")[1],
      // Demo actor public keys (G...). Secrets never leave .env.testnet.
      accounts: {
        operator: operatorAddr,
        agent: env.AGENT_ADDRESS,
        auditor: env.AUDITOR_ADDRESS,
        challenger: env.CHALLENGER_ADDRESS,
        counterparty: env.COUNTERPARTY_ADDRESS,
      },
      contracts: {
        registry: addr.registry,
        reserveVault: addr.reserve_vault,
        auditorStaking: addr.auditor_staking,
        feeEscrow: addr.fee_escrow,
        challengeManager: addr.challenge_manager,
        usdc: usdcAddr,
        paymentRouter: addr.payment_router,
        premiumVault: addr.premium_vault,
        // NOTE: the PremiumVault address is deliberately NOT written here yet.
        // `serializeDeployment`'s contract map lives in `packages/sdk/src`, and
        // this branch is Rust-and-deploy-script-only by design (see
        // docs/V2-CUTOVER.md — the SDK change is the cutover cliff). The address
        // is persisted to .env.testnet above, and the SDK's `contracts` map gains
        // a `premiumVault` key in the same change that regenerates bindings.
      },
    }),
  );
  console.log(`  wrote ${deploymentPath}`);

  // --- Phase B: initialize (all addresses known) ---
  // The arbiter now resolves only FakeSignature. InsufficientReserve,
  // BoundExceeded and ExpiredCertificate are all trustless, which is what this
  // revision is for. It is a separate account (checked above), because the
  // arbiter names the victims who can receive an auditor's slash.
  const arbiter = arbiterAddr;
  // Slashed auditor stake that no arbiter-assessed victim is owed goes here.
  // There is no admin, so this address cannot be changed after initialize.
  const treasury = treasuryAddr;

  console.log("\nInitializing contracts…");

  console.log("  reserve_vault");
  // No operator and no global unlock: balances, locks and unlock times are all
  // keyed by certificate id now, and the operator is read per certificate from
  // the Registry.
  initialize(addr.reserve_vault, operatorSecret, [
    "--registry",
    addr.registry,
    "--challenge_manager",
    addr.challenge_manager,
    "--token",
    usdcAddr,
  ]);

  console.log("  auditor_staking");
  initialize(addr.auditor_staking, operatorSecret, [
    "--challenge_manager",
    addr.challenge_manager,
    "--registry",
    addr.registry,
    "--token",
    usdcAddr,
    "--min_stake",
    AUDITOR_MIN_STAKE,
  ]);

  console.log("  fee_escrow");
  initialize(addr.fee_escrow, operatorSecret, [
    "--challenge_manager",
    addr.challenge_manager,
    "--token",
    usdcAddr,
  ]);

  console.log("  challenge_manager");
  initialize(addr.challenge_manager, operatorSecret, [
    "--registry",
    addr.registry,
    "--auditor_staking",
    addr.auditor_staking,
    "--reserve_vault",
    addr.reserve_vault,
    "--fee_escrow",
    addr.fee_escrow,
    "--token",
    usdcAddr,
    "--arbiter",
    arbiter,
    "--treasury",
    treasury,
    "--min_stake",
    CHALLENGE_MIN_BOND,
  ]);

  console.log("  registry");
  initialize(addr.registry, operatorSecret, [
    "--challenge_manager",
    addr.challenge_manager,
    "--auditor_staking",
    addr.auditor_staking,
  ]);

  console.log("  payment_router");
  initialize(addr.payment_router, operatorSecret, [
    "--registry",
    addr.registry,
    "--token",
    usdcAddr,
  ]);

  console.log("  premium_vault");
  // `treasury`, `rate_bps` and `fee_bps` are frozen here: there is no admin and
  // no setter, so re-pricing coverage means a fresh deployment. That is the same
  // rule the ChallengeManager's treasury follows, and for the same reason — a
  // mutable destination for forfeited money is a prize somebody can aim.
  initialize(addr.premium_vault, operatorSecret, [
    "--registry",
    addr.registry,
    "--challenge_manager",
    addr.challenge_manager,
    "--token",
    usdcAddr,
    "--treasury",
    treasury,
    "--rate_bps",
    PREMIUM_RATE_BPS,
    "--fee_bps",
    PREMIUM_FEE_BPS,
  ]);

  // THE STEP THAT MUST NOT BE SKIPPED.
  //
  // set_router is one-shot and arbiter-gated. Without it, ChallengeManager has
  // no router to read `spent` from, so BoundExceeded and ExpiredCertificate —
  // the two trustless proofs this revision exists to enable — both resolve into
  // `router_not_set`, while every contract test still passes. A deployment that
  // skips this looks healthy and is silently missing half its proof surface.
  console.log("  challenge_manager.set_router");
  invoke(addr.challenge_manager, arbiterSecret, "set_router", ["--router", addr.payment_router]);

  // THE SECOND STEP THAT MUST NOT BE SKIPPED — same trap, different contract.
  //
  // set_premium_vault is one-shot and arbiter-gated, exactly like set_router.
  // Without it the ChallengeManager has no premium vault to call, so step 4 of
  // the settlement waterfall — forfeiting a slashed auditor's unclaimed premium
  // to the victim and the treasury — is silently skipped on every challenge,
  // while every contract test still passes and the premium vault happily takes
  // operators' money it will never forfeit. It is deliberately a skip rather
  // than a panic so that a deployment predating the premium economy can still
  // settle; `challenge_manager.has_premium_vault()` is how you check.
  console.log("  challenge_manager.set_premium_vault");
  invoke(addr.challenge_manager, arbiterSecret, "set_premium_vault", [
    "--premium_vault",
    addr.premium_vault,
  ]);

  console.log(
    `\n✓ All 7 contracts deployed, initialized, router and premium vault wired, written to ${ENV_PATH} and deployments/${LABEL}.json`,
  );
}

main();
