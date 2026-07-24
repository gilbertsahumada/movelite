// Exercises the claim this PR is built on: read-only VM work may overlap,
// while mutations stay exclusive and ordered. Every other file in this suite
// awaits one request at a time, so none of them can observe either property.

import assert from "node:assert/strict";
import {
  Account,
  Aptos,
  AptosConfig,
  Ed25519PrivateKey,
  Network,
} from "@aptos-labs/ts-sdk";

const url = process.env.MOVELITE_URL;
const token = process.env.MOVELITE_TOKEN;
assert(url, "MOVELITE_URL is required");
assert(token, "MOVELITE_TOKEN is required");

const aptos = new Aptos(
  new AptosConfig({ network: Network.CUSTOM, fullnode: `${url}/v1` }),
);
const recipient = `0x${"77".padStart(64, "0")}`;

async function test(name: string, fn: () => Promise<void>): Promise<void> {
  await fn();
  console.log(`PASS: ${name}`);
}

async function ledgerVersion(): Promise<bigint> {
  const response = await fetch(`${url}/v1/`);
  assert.equal(response.status, 200);
  return BigInt(String((await response.json() as Record<string, unknown>).ledger_version));
}

async function fundedAccount(seed: string): Promise<Account> {
  const account = Account.fromPrivateKey({
    privateKey: new Ed25519PrivateKey(`0x${seed.padStart(64, "0")}`),
  });
  const response = await fetch(
    `${url}/mint?address=${account.accountAddress}&amount=10000000000`,
    { method: "POST", headers: { "x-movelite-token": token! } },
  );
  assert.equal(response.status, 200);
  return account;
}

async function main(): Promise<void> {
  await test("concurrent mutations each commit exactly once, in order", async () => {
    const count = 12;
    // Distinct senders: concurrency is the variable under test, not sequence
    // number contention within a single account.
    const signers = await Promise.all(
      Array.from({ length: count }, (_, i) => fundedAccount(`a${i.toString(16)}`)),
    );
    // Build and sign up front so only the submits race.
    const signed = await Promise.all(signers.map(async (signer) => {
      const transaction = await aptos.transaction.build.simple({
        sender: signer.accountAddress,
        data: {
          function: "0x1::aptos_account::transfer",
          typeArguments: [],
          functionArguments: [recipient, 100],
        },
      });
      return {
        transaction,
        senderAuthenticator: aptos.transaction.sign({ signer, transaction }),
      };
    }));

    const before = await ledgerVersion();
    const submitted = await Promise.all(
      signed.map((payload) => aptos.transaction.submit.simple(payload)),
    );

    // Exactly one version per commit: a dropped commit undercounts, a double
    // count overcounts, and a torn update between applying the write set and
    // assigning the version would desynchronise the two.
    const after = await ledgerVersion();
    assert.equal(
      after - before,
      BigInt(count),
      `expected ${count} version increments, got ${after - before}`,
    );

    // Compensating errors could still hit the right total, so require every
    // transaction to be individually recorded and retrievable.
    const hashes = new Set(submitted.map((result) => result.hash));
    assert.equal(hashes.size, count, "submitted transactions shared a hash");
    const records = await Promise.all(
      submitted.map((result) => aptos.getTransactionByHash({ transactionHash: result.hash })),
    );
    for (const [i, record] of records.entries()) {
      assert.equal((record as { success: boolean }).success, true, `transaction ${i} failed`);
    }
    const versions = records.map((record) => BigInt((record as { version: string }).version));
    assert.equal(new Set(versions.map(String)).size, count, "commits shared a version");
    const ordered = [...versions].sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
    assert.equal(
      ordered[count - 1] - ordered[0],
      BigInt(count - 1),
      `versions are not a contiguous run: ${ordered.join(",")}`,
    );
  });

  await test("concurrent read-only work overlaps without mutating state", async () => {
    const signer = await fundedAccount("5");
    const address = signer.accountAddress.toString();
    const transaction = await aptos.transaction.build.simple({
      sender: signer.accountAddress,
      data: {
        function: "0x1::aptos_account::transfer",
        typeArguments: [],
        functionArguments: [recipient, 100],
      },
    });

    const beforeAccount = await aptos.getAccountInfo({ accountAddress: address });
    const before = await ledgerVersion();

    const simulations = await Promise.all(
      Array.from({ length: 16 }, () =>
        aptos.transaction.simulate.simple({
          signerPublicKey: signer.publicKey,
          transaction,
        })),
    );
    for (const [i, [simulation]] of simulations.entries()) {
      assert.equal(simulation.success, true, `simulation ${i}: ${simulation.vm_status}`);
    }
    // Identical input under a shared read lock must give identical output;
    // divergence would mean one simulation observed another's writes.
    const gasUsed = new Set(simulations.map(([simulation]) => simulation.gas_used));
    assert.equal(gasUsed.size, 1, `concurrent simulations disagreed on gas: ${[...gasUsed]}`);

    const afterAccount = await aptos.getAccountInfo({ accountAddress: address });
    assert.equal(await ledgerVersion(), before);
    assert.equal(afterAccount.sequence_number, beforeAccount.sequence_number);
  });
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
