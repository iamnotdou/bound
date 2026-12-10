// Shared helpers for the deploy/setup scripts.
import { spawnSync } from "node:child_process";
import { readFileSync, writeFileSync, existsSync } from "node:fs";
import { resolve } from "node:path";
import { Keypair } from "@stellar/stellar-sdk";

export const ENV_PATH = resolve(__dirname, "..", process.env.BOUND_ENV_FILE ?? ".env.testnet");
export const NETWORK = "testnet";

// Uniform scale for every USDC figure in the deploy and demo scripts. The
// SEP-24 reference anchor caps a transfer at 10 units, so the anchor
// deployment cannot source the hundreds of USDC these scenarios assume.
// Scaling every amount by the same factor shrinks the scenario while
// preserving each ratio the assertions depend on -- DE_MINIMIS_FLOOR_BPS is
// in basis points, so it scales with the bound rather than against it.
// Defaults to 1: unset, every existing script behaves exactly as before.
export const AMOUNT_SCALE = Number(process.env.BOUND_AMOUNT_SCALE ?? 1);

// USDC on Stellar uses 7 decimals — $1 = 1_0000000 stroops.
export const USDC_DECIMALS = 7;
export const usdc = (dollars: number): string =>
  (BigInt(Math.round(dollars * 100)) * BigInt(10) ** BigInt(USDC_DECIMALS - 2)).toString();

// --- .env.testnet read/write -------------------------------------------------

export function readEnv(): Record<string, string> {
  if (!existsSync(ENV_PATH)) throw new Error(`.env.testnet not found at ${ENV_PATH}`);
  const out: Record<string, string> = {};
  for (const line of readFileSync(ENV_PATH, "utf8").split("\n")) {
    const m = line.match(/^([A-Z0-9_]+)=(.*)$/);
    if (m) out[m[1]] = m[2];
  }
  return out;
}

export function writeEnvValues(updates: Record<string, string>): void {
  let content = readFileSync(ENV_PATH, "utf8");
  for (const [key, value] of Object.entries(updates)) {
    const re = new RegExp(`^${key}=.*$`, "m");
    content = re.test(content)
      ? content.replace(re, `${key}=${value}`)
      : `${content.trimEnd()}\n${key}=${value}\n`;
  }
  writeFileSync(ENV_PATH, content);
}

// --- stellar CLI wrappers ----------------------------------------------------

// Synchronous sleep (the CLI calls are blocking, so we stay sync throughout).
function sleepMs(ms: number): void {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

const TRANSIENT =
  /connection reset|connect error|timed out|timeout|temporarily|503|502|429|reset by peer|broken pipe/i;

// `capture` is kept for call-site clarity; stdout is always returned.
// `retry: false` makes a transient failure throw like any other, for callers
// that must check on-chain state before trying again.
function stellar(args: string[], _capture: boolean, retry = true): string {
  const maxAttempts = retry ? 4 : 1;
  for (let attempt = 1; ; attempt++) {
    const r = spawnSync("stellar", args, { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 });

    if (r.error) {
      throw new Error(`stellar ${args.slice(0, 3).join(" ")} … could not run: ${r.error.message}`);
    }

    const stdout = r.stdout ?? "";
    const stderr = r.stderr ?? "";

    if (r.status === 0) {
      if (stderr) process.stderr.write(stderr); // forward progress logs
      return stdout;
    }

    const combined = `${stdout}\n${stderr}`;
    if (attempt < maxAttempts && TRANSIENT.test(combined)) {
      console.warn(`  ↻ retrying (${attempt}/${maxAttempts - 1}) after transient network error…`);
      sleepMs(1500 * attempt);
      continue;
    }

    if (stderr) process.stderr.write(stderr); // surface the real CLI error
    const err = new Error(`stellar ${args.slice(0, 3).join(" ")} … failed (exit ${r.status})`);
    (err as Error & { transient?: boolean }).transient = TRANSIENT.test(combined);
    throw err;
  }
}

/**
 * The address `deploy` will create for this deployer and salt, derived offline
 * by the same CLI and `--network` that deploy with them (no transaction).
 *
 * A contract deployed from an account is addressed by the hash of the network,
 * that account and a 32-byte salt, and creating it needs that account's
 * signature. So the address is known before the contract exists, and nobody
 * else can put a contract there.
 */
export function contractIdFor(saltHex: string, deployerAddress: string): string {
  const out = stellar(
    [
      "contract",
      "id",
      "wasm",
      "--salt",
      saltHex,
      // The id needs only the deployer's public address; passing the G... key
      // keeps the secret off the command line.
      "--source-account",
      deployerAddress,
      "--network",
      NETWORK,
    ],
    true,
  );
  const m = out.match(/C[A-Z2-7]{55}/);
  if (!m) throw new Error(`could not parse contract id from \`contract id wasm\` output:\n${out}`);
  return m[0];
}

/**
 * Deploy a wasm file and run its constructor in the same operation. Returns
 * the new contract id (C...).
 *
 * `constructorArgs` go after `--`, as `--arg_name value` pairs, exactly like
 * `invoke`'s. With a `salt`, the id is the one `contractIdFor` predicted.
 *
 * A salted deploy is not blindly resent. If the CLI reports a timeout after the
 * transaction was in fact accepted, resending the same salt would fail on the
 * contract that now exists there. So after any failure it first checks whether
 * a contract already sits at `expectedId` and accepts it; only a transient
 * failure with nothing deployed is retried.
 */
export function deploy(
  wasmPath: string,
  sourceSecret: string,
  opts: { salt?: string; constructorArgs?: string[]; expectedId?: string } = {},
): string {
  if (opts.salt && opts.expectedId) {
    const expectedId = opts.expectedId;
    const maxAttempts = 4;
    for (let attempt = 1; ; attempt++) {
      try {
        return deployOnce(wasmPath, sourceSecret, opts, false);
      } catch (err) {
        if (contractExists(expectedId)) {
          console.warn(`  ✓ ${expectedId} exists on-chain; the deploy landed despite the error`);
          return expectedId;
        }
        const transient = (err as Error & { transient?: boolean }).transient;
        if (!transient || attempt >= maxAttempts) throw err;
        console.warn(`  ↻ retrying deploy (${attempt}/${maxAttempts - 1}) — nothing deployed yet…`);
        sleepMs(1500 * attempt);
      }
    }
  }
  return deployOnce(wasmPath, sourceSecret, opts, true);
}

/** Whether a contract instance exists at `contractId` on the current network. */
function contractExists(contractId: string): boolean {
  try {
    stellar(["contract", "fetch", "--id", contractId, "--network", NETWORK], true);
    return true;
  } catch {
    return false;
  }
}

function deployOnce(
  wasmPath: string,
  sourceSecret: string,
  opts: { salt?: string; constructorArgs?: string[] },
  retry: boolean,
): string {
  const out = stellar(
    [
      "contract",
      "deploy",
      "--wasm",
      wasmPath,
      ...(opts.salt ? ["--salt", opts.salt] : []),
      "--source-account",
      sourceSecret,
      "--network",
      NETWORK,
      ...(opts.constructorArgs ? ["--", ...opts.constructorArgs] : []),
    ],
    true,
    retry,
  );
  const m = out.match(/C[A-Z2-7]{55}/);
  if (!m) throw new Error(`could not parse contract id from deploy output:\n${out}`);
  return m[0];
}

/** Invoke a contract function. Returns the CLI's stdout (JSON for reads). */
export function invoke(
  contractId: string,
  sourceSecret: string,
  fn: string,
  args: string[],
): string {
  return stellar(
    [
      "contract",
      "invoke",
      "--id",
      contractId,
      "--source-account",
      sourceSecret,
      "--network",
      NETWORK,
      "--",
      fn,
      ...args,
    ],
    false,
  ).trim();
}

/** Deterministic SAC id for a classic asset (no transaction). */
export function assetSacId(asset: string): string {
  const out = stellar(["contract", "id", "asset", "--asset", asset, "--network", NETWORK], true);
  const m = out.match(/C[A-Z2-7]{55}/);
  if (!m) throw new Error(`could not resolve SAC id for ${asset}:\n${out}`);
  return m[0];
}

/** Deploy (idempotently) the Stellar Asset Contract wrapping `asset`, return its id. */
export function deployAssetSac(asset: string, sourceSecret: string): string {
  const id = assetSacId(asset); // deterministic — same for any given asset/network
  // Probe: a read only succeeds if the contract is already deployed.
  try {
    stellar(
      [
        "contract",
        "invoke",
        "--id",
        id,
        "--source-account",
        sourceSecret,
        "--network",
        NETWORK,
        "--",
        "decimals",
      ],
      true,
    );
    return id; // already deployed
  } catch {
    // not deployed yet — deploy it
  }
  stellar(
    [
      "contract",
      "asset",
      "deploy",
      "--asset",
      asset,
      "--source-account",
      sourceSecret,
      "--network",
      NETWORK,
    ],
    true,
  );
  return id;
}

/** Open a trustline so the source account can hold `line` (e.g. "USDC:G..."). */
export function changeTrust(line: string, sourceSecret: string): void {
  stellar(
    [
      "tx",
      "new",
      "change-trust",
      "--line",
      line,
      "--source-account",
      sourceSecret,
      "--network",
      NETWORK,
    ],
    false,
  );
}

/** Mint `amount` of the SAC asset to `to`. Must be signed by the issuer. */
export function mint(sac: string, issuerSecret: string, to: string, amount: string): void {
  invoke(sac, issuerSecret, "mint", ["--to", to, "--amount", amount]);
}

/**
 * The classic asset a SAC wraps, as `CODE:ISSUER`.
 *
 * Read off the token rather than configured: the deployment record already
 * names the token, and a second env var naming its issuer is a second thing
 * that can disagree with it. A SAC's `name` is the asset it wraps.
 */
export function assetLine(sac: string, sourceSecret: string): string {
  return invoke(sac, sourceSecret, "name", []).trim().replace(/^"|"$/g, "");
}

/**
 * Put `amount` of the deployment's USDC in a fresh account's hands: open its
 * trustline, then *mint* if the operator issues this asset and *transfer* if it
 * does not.
 *
 * The two branches are not an implementation detail. On the mock deployment the
 * operator is the issuer and a demo run costs nothing, so the script prints the
 * money it needs. On the anchor deployment the money is the anchor's, it was
 * deposited across a real SEP-24 rail, there is a finite amount of it, and a
 * run spends it. Minting is not available at any price — which is the whole
 * difference between a demo token and a fiat rail, expressed as a branch.
 *
 * Returns which branch it took, so a caller can say so rather than claim both.
 */
export function seedUsdc(
  sac: string,
  operatorSecret: string,
  to: Keypair,
  amount: bigint | string,
): "minted" | "transferred" {
  const line = assetLine(sac, operatorSecret);
  const issuer = line.split(":")[1];
  const operator = Keypair.fromSecret(operatorSecret).publicKey();

  changeTrust(line, to.secret());

  if (issuer === operator) {
    mint(sac, operatorSecret, to.publicKey(), amount.toString());
    return "minted";
  }
  invoke(sac, operatorSecret, "transfer", [
    "--from",
    operator,
    "--to",
    to.publicKey(),
    "--amount",
    amount.toString(),
  ]);
  return "transferred";
}
