import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import {
  Account,
  Aptos,
  AptosConfig,
  Ed25519PrivateKey,
  Network,
} from "@aptos-labs/ts-sdk";

const url = process.env.MOVELITE_URL;
const token = process.env.MOVELITE_TOKEN;
const sessionDir = process.env.MOVELITE_SESSION_DIR;
assert(url, "MOVELITE_URL is required");
assert(token, "MOVELITE_TOKEN is required");
assert(sessionDir, "MOVELITE_SESSION_DIR is required");

const aptos = new Aptos(
  new AptosConfig({ network: Network.CUSTOM, fullnode: `${url}/v1` }),
);
const transferRecipient = `0x${"42".padStart(64, "0")}`;
const requiredLedgerHeaders = [
  "x-aptos-chain-id",
  "x-aptos-ledger-version",
  "x-aptos-ledger-oldest-version",
  "x-aptos-ledger-timestampusec",
  "x-aptos-epoch",
  "x-aptos-block-height",
  "x-aptos-oldest-block-height",
];

function checkLedgerHeaders(response: Response): void {
  for (const name of requiredLedgerHeaders) {
    assert(response.headers.get(name), `missing ${name} on ${response.status} response`);
  }
}

async function test(name: string, fn: () => Promise<void>): Promise<void> {
  await fn();
  console.log(`PASS: ${name}`);
}

async function ledgerVersion(): Promise<string> {
  const response = await fetch(`${url}/v1/`);
  assert.equal(response.status, 200);
  return String((await response.json() as Record<string, unknown>).ledger_version);
}

function persistedState(): string {
  return ["config.json", "delta.json"]
    .map((name) => readFileSync(resolve(sessionDir, name), "utf8"))
    .join("\n");
}

async function main(): Promise<void> {
  await test("ledger info keeps the Aptos JSON and header contract", async () => {
    const response = await fetch(`${url}/v1/`);
    assert.equal(response.status, 200);
    checkLedgerHeaders(response);
    const body = await response.json() as Record<string, unknown>;
    assert.equal(typeof body.chain_id, "number");
    assert.equal(typeof body.ledger_version, "string");
    assert.equal(body.node_role, "full_node");
  });

  await test("error responses retain ledger headers and status codes", async () => {
    const missing = await fetch(`${url}/v1/transactions/by_hash/0xdeadbeef`);
    assert.equal(missing.status, 404);
    checkLedgerHeaders(missing);

    const unsupported = await fetch(`${url}/v1/transactions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    });
    assert.equal(unsupported.status, 415);
    checkLedgerHeaders(unsupported);
    assert.equal((await unsupported.json()).error_code, "unsupported_media_type");

    const unacceptable = await fetch(`${url}/v1/transactions/simulate`, {
      method: "POST",
      headers: { accept: "application/x-bcs" },
      body: new Uint8Array(),
    });
    assert.equal(unacceptable.status, 406);
    checkLedgerHeaders(unacceptable);
  });

  await test("mint is auth-gated", async () => {
    const endpoint = `${url}/mint?address=0x42&amount=1`;
    const missing = await fetch(endpoint, { method: "POST" });
    assert.equal(missing.status, 401);
    checkLedgerHeaders(missing);

    const wrong = await fetch(endpoint, {
      method: "POST",
      headers: { "x-movelite-token": "wrong" },
    });
    assert.equal(wrong.status, 401);

    const accepted = await fetch(endpoint, {
      method: "POST",
      headers: { "x-movelite-token": token },
    });
    assert.equal(accepted.status, 200);
    assert.equal((await accepted.json()).status, "ok");
  });

  await test("the Aptos SDK reads ledger and framework account data", async () => {
    const ledger = await aptos.getLedgerInfo();
    assert(ledger.chain_id > 0);
    const account = await aptos.getAccountInfo({ accountAddress: "0x1" });
    assert.equal(typeof account.sequence_number, "string");
    assert.equal(typeof account.authentication_key, "string");
  });

  await test("simulation succeeds without mutating sender sequence or ledger version", async () => {
    const signer = Account.fromPrivateKey({
      privateKey: new Ed25519PrivateKey(`0x${"1".padStart(64, "0")}`),
    });
    const address = signer.accountAddress.toString();
    const funded = await fetch(`${url}/mint?address=${address}&amount=10000000000`, {
      method: "POST",
      headers: { "x-movelite-token": token },
    });
    assert.equal(funded.status, 200);

    const beforeAccount = await aptos.getAccountInfo({ accountAddress: address });
    const beforeLedger = await ledgerVersion();
    const filesBefore = persistedState();
    const transaction = await aptos.transaction.build.simple({
      sender: signer.accountAddress,
      data: {
        function: "0x1::aptos_account::transfer",
        typeArguments: [],
        functionArguments: [transferRecipient, 100],
      },
    });
    const [simulation] = await aptos.transaction.simulate.simple({
      signerPublicKey: signer.publicKey,
      transaction,
    });
    assert.equal(simulation.success, true, simulation.vm_status);

    const afterAccount = await aptos.getAccountInfo({ accountAddress: address });
    const afterLedger = await ledgerVersion();
    assert.equal(afterAccount.sequence_number, beforeAccount.sequence_number);
    assert.equal(afterLedger, beforeLedger);
    assert.equal(persistedState(), filesBefore, "simulate must not write session files");
  });
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
