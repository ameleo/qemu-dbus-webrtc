# Contributing

Thank you for your interest. The project is at an early stage: please open an issue to discuss
any large change before starting on it.

This project follows the [Contributor Covenant](CODE_OF_CONDUCT.md); report unacceptable behavior to
opensource@ameleo.fr.

## Developer Certificate of Origin

Every commit must be signed off, certifying that you wrote it or have the right to submit it
under the project's license ([Developer Certificate of Origin](https://developercertificate.org/)):

    git commit -s

This adds a `Signed-off-by: Your Name <you@example.com>` line with your real name. A check on
every pull request rejects commits without it. No contributor license agreement is required.

## License of contributions

Contributions are accepted under the Mozilla Public License 2.0, the project's license. New source
files start with the SPDX identifier:

```rust
// SPDX-License-Identifier: MPL-2.0
```

The exception is [crates/agent-protocol](crates/agent-protocol), the guest agent's D-Bus
contract: its contributions are accepted under the MIT or Apache 2.0 license, at the user's
option, and its files start with `// SPDX-License-Identifier: MIT OR Apache-2.0`.

## Commits and pull requests

- Write code comments, commit messages and pull request descriptions in English.
- One topic per pull request; describe why the change is needed, what it does, and how it was
  tested.
- Keep `cargo fmt`, `cargo clippy` and `cargo test` clean; continuous integration runs them.
- Code that reads bytes from outside (a client, the guest, a caller of the library) gets a fuzz
  target in `fuzz/` ([cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), nightly): what must
  hold whatever the bytes, not only "no panic". Continuous integration runs each target briefly
  on pull requests and longer every night:

      cd fuzz && cargo +nightly fuzz run <target>

`main` only changes through pull requests, the maintainer's included, once the `rust`, `fuzz` and
`sign-off` checks pass. The first two have nothing to build, and pass at once, when a pull request
changes documentation only.

## AI-assisted contributions

AI coding assistants may be used, as in the Linux kernel and LLVM, on these conditions:

- A human reviews, understands and tests everything submitted, and answers for it in review.
- Substantial AI assistance is disclosed with an `Assisted-by:` trailer naming the assistant and
  model, and any tools it ran:

      Assisted-by: Claude:claude-opus-5-5
      Signed-off-by: Your Name <you@example.com>

- Only the human contributor signs off: an assistant cannot certify the Developer Certificate of
  Origin, and is not credited as a co-author.

Routine tools (editor completion of a few words, formatters, compilers) need no mention.

## Reporting security issues

Do not open a public issue for a vulnerability: see [SECURITY.md](SECURITY.md).
