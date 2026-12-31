# Contributing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Everything is in English: code, commits, pull requests and documents.

## Branches

- `main`: released versions only.
- `develop`: integration. Pull requests target it.
- `feature/<topic>` and `bugfix/<topic>`: one change, branched from `develop`.

## Commits

- [Conventional Commits](https://www.conventionalcommits.org/) in one line, 72
  characters at most after the prefix. CI rejects anything else.
- One concern in each, and each one builds and passes the tests on its own.

## Pull requests

- One behaviour each, and at most 400 changed lines, `Cargo.lock` aside. More
  only when it cannot be split, with the reason in the description.
- The body says what changed, why, and the evidence: numbers and output, not
  "tests pass".
- Merged with a merge commit once CI is green on Linux and Windows.

## Code

- The least code that solves it. A comment only for what the code cannot say.
- A claim about speed comes with the measurement, the machine and the command.
- `unsafe` only at the edge with the system, the processor or the graphics
  card, with a `SAFETY` comment that says why it holds.
- Tests need no graphics card, network or administrator rights.
- A new dependency needs a reason, and a licence compatible with MIT.
