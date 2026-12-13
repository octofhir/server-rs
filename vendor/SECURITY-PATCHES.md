# Temporary dependency security patches

These are unpublished source patches; the server/package release versions are unchanged.
Upstream licenses are preserved in each directory. Remove each patch when the parent
dependency accepts the corresponding fixed upstream release.

* `lru`: crates.io 0.16.4, with `LruCache::pop` detaching its node before invoking the
  stored key's destructor. This backports the panic-safety ordering fix described in
  [RUSTSEC-2026-0253](https://rustsec.org/advisories/RUSTSEC-2026-0253.html) without changing
  async-graphql's dependency API. The regression test exercises cache use after a key's
  destructor panics. Other lru versions in the graph remain registry dependencies.

## Retired patches

The workspace now resolves `rusqlite` 0.43.0 and `libsqlite3-sys` 0.40.0
through the pinned Canonical Manager revision. These versions provide
bundled SQLite 3.54.1, the same version used by the local backport for
[RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html).
The SQLCipher backend remains disabled. The `vendor/rusqlite` 0.40.2 copy
is retained for reference and is no longer a Cargo patch.
