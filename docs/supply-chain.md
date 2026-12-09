# Supply chain: RustSec advisories in Cargo.lock

Every advisory that applies to the lockfile is either fixed by an update or listed here with
the reason it stays. The list is the 13 entries the security review of 2026-12-02 found
applying to the lockfile; the crates pulling each in were read from `cargo tree`.

## Fixed by a compatible update

`cargo update -p ctutils -p rustix@1.1.5 -p url` (run 2026-12-09; it also moved
`form_urlencoded` 1.2.2 → 1.2.3 with `url`). The workspace's tests and the app's build pass on it.

| Advisory | Crate | Kind | Patched | Now | Pulled in by |
|---|---|---|---|---|---|
| RUSTSEC-2026-0385 | ctutils 0.4.3 | non-constant-time masks | 0.4.4 | 0.4.9 | hkdf → libp2p-identity → multiaddr → neptune-rpc-api |
| RUSTSEC-2026-0486 | rustix 1.1.5 | unsound xattr call | 1.1.6 | 1.1.6 | file system helpers |
| RUSTSEC-2026-0592 | url 2.5.8 | stack overflow in `Url::origin()` on nested `blob:` URLs | 2.5.9 | 2.5.9 | Slint's compiler (build time), multiaddr |

The lockfile also holds rustix 0.38.44, which the review's list did not name as affected; a
`cargo audit` run confirms or names it.

## Kept, with the reason

| Advisory | Crate | Why it stays |
|---|---|---|
| RUSTSEC-2026-0620 | curve25519-dalek 4.1.3 | The bug is in the AVX-512 backend, built only for x86_64 with that backend chosen; the app is built for wasm32 and the provider and solver for arm64, which use the serial backend. The fix is in 5.x, which ed25519-dalek 2.x (signatures) and x25519-dalek 2.x (sealing) do not take yet. |
| RUSTSEC-2026-0387 | crypto-bigint 0.5.5 | Timing variability in constant-time operations, pulled in by k256 0.13: the solver's test-network signer (`evm-signer`) and the vendored Neptune wallet's hybrid addresses. The fix needs k256 0.14, a major update of vendored Neptune code that belongs upstream. An attacker would need to time this machine's own operations. |
| RUSTSEC-2025-0141 | bincode 1.3.3 | Unmaintained, no patch. Used by vendored Neptune consensus code for its own encodings. |
| RUSTSEC-2025-0141 | bincode 2.0.1 | Unmaintained, no patch. Not in the normal build of this workspace. |
| RUSTSEC-2026-0543 | chrono 0.4.45 | Unmaintained, no patch. Slint's core (the app's interface). |
| RUSTSEC-2026-0441 | pin-utils 0.1.1 | Unmaintained, no patch. A Slint build-time macro. |
| RUSTSEC-2026-0192 | ttf-parser 0.25.1 | Unmaintained, no patch. Not in the normal build for the targets used. |
| RUSTSEC-2026-0370, -0371, -0372 | zvariant, zbus_names, zvariant_derive | Unmaintained, no patch. Linux desktop bus only; not built for the targets used. |

## Checking again

Run the RustSec check before each release, from the repository root:

```bash
cargo audit
```

A new advisory is fixed or added to the table above with its reason.
