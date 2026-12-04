# Third-party license exceptions

qrab's code is Apache-2.0. Third-party components must be licensed under the
[CNCF allowed third-party license list][policy] or covered by an approved CNCF
exception ([exceptions.cncf.io](https://exceptions.cncf.io); the source data is
`license-exceptions/exceptions.json` in [cncf/foundation][foundation]).

`cargo deny --locked check licenses` enforces this for Cargo dependencies
using [`deny.toml`](../deny.toml): its `allow` list is the CNCF list, and every
crate outside it has a per-crate exception that names one of the requests below.
`contrib/check-runtime.sh` runs the check when `cargo-deny` is installed.
cargo-deny passes an `OR` expression when any branch is allowed, so dual
licenses such as `Unlicense OR MIT` or `Apache-2.0 OR BSL-1.0` need no
exception. It treats a `WITH` expression as its own license: allowing
Apache-2.0 does not satisfy `Apache-2.0 WITH LLVM-exception`.

The CNCF exception records were checked on 2026-11-18 (data last updated
2026-09-07). None of the licenses below has an approved record that covers
qrab's use, so each has a request ready to file. File them with the
[license exception request template][template] in cncf/foundation, one issue
per license, once qrab is a CNCF project. When one is approved, replace the
`pending:` comment in `deny.toml` with the exception id and issue URL.

Versions are from `Cargo.lock` at the time of writing. Every crate is
unmodified and fetched from crates.io at build time; no third-party Rust source
is stored in the repository.

[policy]: https://github.com/cncf/foundation/blob/main/policies-guidance/allowed-third-party-license-policy.md
[foundation]: https://github.com/cncf/foundation/tree/main/license-exceptions
[template]: https://github.com/cncf/foundation/issues/new?template=license-exception-request.yaml

## Summary

| License | Components | Use | Prior CNCF record |
| --- | --- | --- | --- |
| [Unicode-3.0](#unicode-30) | unicode-ident | build time | Unicode-DFS-2016 blanket, exc-2026-02-18-001 (predecessor license) |
| [Unicode-3.0](#unicode-30) | ICU4X crates (18) | runtime; the three `*-derive` crates build time | Unicode-DFS-2016 blanket, exc-2026-02-18-001 (predecessor license) |
| [CDLA-Permissive-2.0](#cdla-permissive-20) | webpki-root-certs | wasm32 and dev only | webpki-roots under MPL-2.0, exc-2022-04-12-011 (former license) |
| [CDLA-Permissive-2.0](#cdla-permissive-20) | webpki-roots | runtime | webpki-roots under MPL-2.0, exc-2022-04-12-011 (former license) |
| [Apache-2.0 WITH LLVM-exception](#apache-20-with-llvm-exception) | ar_archive_writer | build time | none |

## Unicode-3.0

**Request: blanket exception for Unicode-3.0, or exception for qrab.**

| Component | Version | Upstream URL | License |
| --- | --- | --- | --- |
| icu_collections | 2.4.0 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| icu_locale_core | 2.4.0 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| icu_normalizer | 2.4.0 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| icu_normalizer_data | 2.4.0 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| icu_properties | 2.4.0 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| icu_properties_data | 2.4.0 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| icu_provider | 2.4.0 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| litemap | 0.8.3 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| potential_utf | 0.1.6 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| tinystr | 0.8.5 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| writeable | 0.6.4 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| yoke | 0.8.4 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| yoke-derive | 0.8.4 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| zerofrom | 0.1.8 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| zerofrom-derive | 0.1.8 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| zerotrie | 0.2.5 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| zerovec | 0.11.9 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| zerovec-derive | 0.11.7 | https://github.com/unicode-org/icu4x | Unicode-3.0 |
| unicode-ident | 1.0.27 | https://github.com/dtolnay/unicode-ident | (MIT OR Apache-2.0) AND Unicode-3.0 |

- **How qrab uses it:**
  - unicode-ident supplies the Unicode identifier tables for `proc-macro2`,
    which procedural macros use at compile time.
  - ICU4X provides Unicode normalization and properties for IDNA in the `url`
    crate (`url` → `idna` → `idna_adapter` →
    `icu_properties`/`icu_normalizer`). qrab reaches `url` directly and
    through crates such as `reqwest`, so ICU4X is linked into every qrab
    binary that parses URLs.
- **Modified:** no. Fetched from crates.io at build time; nothing is stored in
  the qrab repository.
- **Runtime or build time:** unicode-ident is build time only.
  ICU4X is statically linked into the shipped binaries, except
  `yoke-derive`, `zerofrom-derive` and `zerovec-derive`, procedural macros
  that run only at build time.
- **Distribution and integration model:** User-Fetched Dependency (fetched by
  Cargo).
  ICU4X is also CNCF-Distributed, in the binaries.
- **Structural separation:** Separated Component (separate crates fetched at
  build time). **Communication:** Static Linking. **Data exchange:** Tightly
  Coupled (Rust library calls).
- **Notes for reviewers:** Unicode-3.0 is the OSI-approved successor of
  Unicode-DFS-2016, which the CNCF already approved for all projects
  (exc-2026-02-18-001, [cncf/foundation#1242][textseg]). It is a permissive
  notice-only license.
  ICU4X is the Unicode Consortium's own implementation and sits under `url`,
  one of the most widely used Rust crates, so a blanket exception would serve
  every CNCF Rust project.

[textseg]: https://github.com/cncf/foundation/issues/1242

## CDLA-Permissive-2.0

**Request: blanket exception for the crates of the webpki-roots project
under CDLA-Permissive-2.0, or exception for qrab.**

| Component | Version | Upstream URL | License |
| --- | --- | --- | --- |
| webpki-roots | 1.0.12 | https://github.com/rustls/webpki-roots | CDLA-Permissive-2.0 |
| webpki-root-certs | 1.0.12 | https://github.com/rustls/webpki-roots | CDLA-Permissive-2.0 |

- **How qrab uses it:**
  - webpki-root-certs is a wasm32-only and dev-only dependency of
    `rustls-platform-verifier`, which `kube-client` brings in; it is in
    `Cargo.lock` but not built into the Linux binaries qrab ships.
  - webpki-roots is the Mozilla CA root store compiled into rustls clients.
    The base-image import Jobs (`qrab-operator image-job`) trust only these
    roots for their HTTPS downloads.
- **Modified:** no. Fetched from crates.io at build time.
- **Runtime or build time:** webpki-root-certs is not built for Linux.
  webpki-roots is runtime data (the certificate list), statically linked
  into binaries that make TLS client connections.
- **Distribution and integration model:** User-Fetched Dependency.
  webpki-roots is also CNCF-Distributed, in the binaries.
- **Structural separation:** Separated Component. **Communication:** Static
  Linking. **Data exchange:** Arms-Length Only (DER certificate data).
- **Notes for reviewers:** The CNCF approved webpki-roots for all projects
  under its former MPL-2.0 license (exc-2022-04-12-011,
  [cncf/foundation#172][webpki]). Upstream now licenses its crates under
  CDLA-Permissive-2.0, a data license, since their content is derived from
  the Mozilla / CCADB root list. CDLA-Permissive-2.0 is a permissive data
  license with no share-alike terms.
- **Alternative:** have the import Jobs trust the operator image's system
  CA bundle instead.
  That removes webpki-roots from runtime but changes which roots qrab
  trusts, so it is a separate change.

[webpki]: https://github.com/cncf/foundation/issues/172

## Apache-2.0 WITH LLVM-exception

**Request: exception for qrab, or a ruling that Apache-2.0 WITH LLVM-exception
is covered by Apache-2.0.**

| Component | Version | Upstream URL | License |
| --- | --- | --- | --- |
| ar_archive_writer | 0.5.5 | https://github.com/rust-lang/ar_archive_writer | Apache-2.0 WITH LLVM-exception |

- **How qrab uses it:** a build dependency of `psm` (`stacker` →
  `pest_stack_guard` → `pest`, reached from `kube-client`'s `jsonpath-rust`).
  `psm`'s build script uses it to write a static archive of its assembly
  stubs. Its code is not linked into any qrab binary.
- **Modified:** no. Fetched from crates.io at build time.
- **Runtime or build time:** build time only.
- **Distribution and integration model:** User-Fetched Dependency (build time).
  **Structural separation:** Separated Component. **Communication:** Separate
  Process (runs inside a Cargo build script). **Data exchange:** Arms-Length
  Only (writes an archive file).
- **Notes for reviewers:** the LLVM exception only adds permissions to
  Apache-2.0 (it waives the attribution requirement for object code compiled
  from the software and resolves GPL-2.0 compatibility). Other crates in the
  tree offer `Apache-2.0 WITH LLVM-exception` alongside `Apache-2.0` or `MIT`
  and pass without an exception; ar_archive_writer offers only the `WITH` form.
