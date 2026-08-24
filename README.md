# onchain-site

Store a static website **in a Solana account** and serve it straight out of a validator.
No IPFS, no pinning service, no gateway holding your bytes — `getAccountInfo` returns
the site.

Built against `index.html` (24,435 bytes), which gzips to 6,170.

---

## What it actually costs

| | gzip (default) | `--raw` |
|---|---|---|
| Bytes stored | 6,170 | 24,435 |
| Account size | 6,298 | 24,563 |
| **Rent deposit** | **0.044725 SOL** (~$4.28) | **0.171849 SOL** (~$16.44) |
| `grow` calls | 1 | 3 |
| `write_chunk` txs | 8 | 28 |
| Total txs | 12 | 34 |
| Tx fees | 0.00006 SOL | 0.00017 SOL |

Rent is a **refundable deposit**, not a fee — `--close` returns every lamport.
Compression is doing real work here: 4x less rent and 4x fewer transactions.

Rent is fixed by protocol: `(128 + data_size) × 3480 × 2` lamports, i.e. 6,960
lamports/byte, ≈ 0.00000696 SOL/byte. It does not vary with congestion.

---

## The three limits that shape the whole design

Everything awkward about this program traces back to one of these:

**1. CPI-created accounts cap at 10,240 bytes.** Anchor's `init` goes through a
System Program CPI, so `space = 30_000` simply fails. We allocate a **128-byte
header** at init and grow afterward.

**2. `realloc` adds at most 10,240 bytes per instruction** (`MAX_PERMITTED_DATA_INCREASE`).
So `grow` is called in a loop, once per 10KB, each in its own transaction. Accounts
top out at 10 MB.

**3. A transaction is capped at 1,232 bytes.** After one signature (65), the message
header (3), four account keys (129), a blockhash (32) and the instruction envelope,
there is a little under 1,000 bytes left. `CHUNK = 880` leaves margin — push it to
1,000 and you get sporadic "encoded transaction too large" failures on some chunks.

A fourth one bites if you are not careful: **the BPF heap is 32 KB**. If you
Borsh-deserialize a 24KB payload into a struct you will blow it. `write_chunk` and
`verify` touch the payload through `try_borrow_mut_data()` and never deserialize it,
so the program works identically at 6 KB and 6 MB.

---

## Layout

Byte 0 to 128 is the header; everything after byte 128 is the site.

```
  0..8    Anchor discriminator
  8..40   authority        Pubkey
 40..72   name             [u8; 32]
 72..104  content_hash     [u8; 32]   sha256, committed BEFORE any byte is uploaded
104..108  total_len        u32
108..112  written_len      u32        high-water mark
112       encoding         u8         0 identity, 1 gzip
113       mime             u8         0 text/html
114       finalized        bool
115       bump             u8
116..128  reserved
128..     the site
```

The site PDA is derived from `["site", authority, name]`, so one wallet can host many
sites and every address is deterministic.

---

## Run it

```bash
solana-keygen new                       # if you don't have a keypair
solana config set --url devnet
solana airdrop 2

anchor keys sync                        # rewrite declare_id! with your real program id
anchor build
anchor deploy --provider.cluster devnet

npm install
export ANCHOR_WALLET=~/.config/solana/id.json
npx ts-node app/deploy.ts ./index.html my-portfolio
```

Output ends with the site PDA. Open `app/viewer.html?account=<PDA>&cluster=devnet`
and the page renders from chain.

To tear it down and get the SOL back:

```bash
npx ts-node app/deploy.ts ./index.html my-portfolio --close
```

---

## Troubleshooting: `feature 'edition2024' is required`

```
error: failed to download `block-buffer v0.12.1`
  feature `edition2024` is required
  ...not stabilized in this version of Cargo (1.79.0)
```

Nothing to do with this program. Crates across the ecosystem have moved to Rust
edition 2024, and the Rust inside older Solana platform-tools cannot parse their
manifests. Two fixes:

**Update the toolchain (do this).** Cargo 1.79 shipped in 2024.

```bash
rustup update stable
agave-install update          # or: sh -c "$(curl -sSfL https://release.anza.xyz/stable/install)"
avm install 0.31.1 && avm use 0.31.1
```

`Anchor.toml` already pins `anchor_version` and `solana_version`, so once `avm` is
present Anchor installs and switches to the right pair by itself. For a cohort this
matters more than it looks — it is the difference between one toolchain and thirty.

**Or pin the dependency tree (works on 1.79 today).**

```bash
./scripts/pin-for-old-toolchain.sh
anchor build
```

The `Cargo.lock` shipped here already has those pins applied, so a plain
`anchor build` should work as-is. Run the script only if you regenerate the lock.

What is actually pinned, and why:

| Crate | Pin | Reason |
|---|---|---|
| `blake3` | 1.8.0 | 1.8.7 pulls `digest` 0.11 → `block-buffer` 0.12 (edition 2024) |
| `proc-macro-crate` | 3.4.0 | 3.5.0 pulls `toml_edit` 0.25 (edition 2024) |
| `indexmap` | 2.11.4 | 2.14 and its `hashbrown` are edition 2024 |
| `toml_parser` | 1.0.6 | 1.1.x is edition 2024 |
| `zeroize` | 1.8.1 | 1.9.0 is edition 2024 |
| `unicode-segmentation` | 1.12.0 | 1.13 declares `rust-version = 1.85` |

With those applied, all 213 crates in the graph are edition 2021 with an MSRV of
1.79 or lower.

Two gotchas if you debug this yourself: `cargo update -p <name>` is **ambiguous**
when two majors of a crate are in the tree — cargo prints the fully-qualified
`name@version` specs to use instead. And `cargo update -p block-buffer --precise 0.12.1`
resolves nothing useful, because `block-buffer` is not the crate that chose that
version. Walk up with `cargo tree -i` to find who did.

---

## Instruction flow

| Instruction | What it does |
|---|---|
| `initialize` | Creates the PDA with 128 bytes. Commits `total_len` and `content_hash` up front. |
| `grow` | Extends by up to 10,240 bytes and tops up rent. Call until full size. |
| `write_chunk` | Copies bytes into the account at an offset. Order does not matter. |
| `finalize` | Requires `written_len == total_len`, then seals the account. |
| `verify` | Recomputes sha256 on-chain and compares to the committed hash. Needs a compute budget bump. |
| `close_site` | Refunds all rent to the authority. |

`verify` is the part worth showing off. The hash is committed **before** the first
chunk lands, so a successful verify proves the chain holds exactly the file you
intended — the uploader cannot substitute content halfway through. `viewer.html`
recomputes the same hash in the browser, so the reader trusts neither the uploader
nor the RPC.

---

## Notes

- `write_chunk` is idempotent and order-independent, which is why `deploy.ts` fires
  six at a time and retries. A dropped blockhash on chunk 14 of 28 is normal.
- Re-running `deploy.ts` against an existing account resumes rather than restarting.
- `viewer.html` renders into a sandboxed iframe. That is deliberate: you are
  executing bytes some arbitrary wallet wrote to an account.
- Gzip in the browser uses `DecompressionStream`, which is native everywhere modern —
  no library.
