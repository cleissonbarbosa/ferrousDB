# Security Policy

## Supported Versions

| Version | Supported |
|---------|-----------|
| `0.1.x` | Yes |
| `0.1.0-rc.*` | No (pre-releases; upgrade to `0.1.0`+) |

## Reporting a Vulnerability

If you discover a security vulnerability (such as memory/panic bugs in file or SQL decoding, cryptographic issues in `EncryptedVfs`, lock/isolation bypasses, or execution-limit bypasses):

- **Please do not open a public GitHub issue** with exploit details before a fix is available.
- Report privately using **GitHub Security Advisories** ("Report a vulnerability" under the repository's **Security** tab):
  `https://github.com/cleissonbarbosa/FerrousDB/security/advisories/new`
- Include a minimal reproducer (SQL script, `.ferrous` file bytes, or Rust snippet), the FerrousDB version, and the expected vs. actual behavior.

## Security & Integrity Architecture

- **Memory safety:** FerrousDB is written in safe Rust; the single `unsafe` block is optional x86 SSE4.2 hardware CRC-32C acceleration (`ferrous_storage::checksum`), which performs no raw pointer reads. C-ABI entry points (`ferrous_ffi`) wrap every call in `catch_unwind`.
- **File & WAL integrity:** Every 4 KiB Format v2 page carries a page-ID-bound CRC-32C checksum, and WAL frames carry chained 64-bit CRC-32C checksums. Corrupt or truncated files are rejected without overwriting data.
- **Encryption-at-rest:** `Database::open_encrypted` uses pure-Rust RFC 8439 **XChaCha20-Poly1305** AEAD (`EncryptedVfs`) aligned to pages and WAL frames, verified under power-loss and torn-write Deterministic Simulation Testing. Key management and zeroization of caller-provided key material remain the responsibility of the host application.
- **Engine-enforced guardrails:** `ExecutionLimits` (`--read-only`, `--no-write`, `--no-schema`, `--no-drop`, `--require-where`, `--max-rows`) are enforced inside the database engine across all interfaces (CLI, MCP, pgwire, C-ABI, WASM).
- **Automated auditing:** CI runs `cargo audit` on every push and pull request across all four lock files (`Cargo.lock`, `gui/Cargo.lock`, `compat/Cargo.lock`, `fuzz/Cargo.lock`).

## Verifying Release Artifacts

Release binaries are not yet code-signed with platform certificates (macOS/Windows may warn on first GUI launch), so every release publishes both `SHA256SUMS` and GitHub build provenance attestations:

```sh
gh attestation verify FILE --repo cleissonbarbosa/FerrousDB
```

The shell installer (`packaging/install.sh`) verifies every downloaded archive against the release's `SHA256SUMS` before installing.
