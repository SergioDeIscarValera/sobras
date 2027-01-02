# Security

## Reporting

Do not open a public issue. Use [Report a vulnerability](https://github.com/SergioDeIscarValera/sobras/security/advisories/new),
in the Security tab, which reaches the maintainer in private. Say what you did,
what happened and on which version. Only the latest release gets fixes.

## What it trusts

Sobras runs commands that arrive from the network: that is its purpose.

- Every machine has an Ed25519 key, in a file that only its user can read. Both
  sides prove theirs before anything is said, over TLS 1.3 with post-quantum
  key exchange. There are no passwords and no certificates.
- A machine only obeys the coordinator whose key it was given.
- The coordinator only speaks to machines somebody approved. An approved machine
  receives work. It cannot send any, unless it was approved with `--sender`.
- **Whoever may send work can run anything on every machine of the pool**, as the
  user that runs `sobras join`. Commands are not isolated from that user's files.
- A machine of the pool can lie about its results. Approve only your own.
- Names of files from other machines are refused if they lead out of their folder,
  and contents are checked against their BLAKE3 hash.

`sobras join` answers on port 7629, to give other machines parts of the files
that jobs use, and to join the programs of a job for a team. It asks the coordinator if
the key of the caller is in the pool before it reads anything else, and it runs nothing
from there.

The programs of a team listen only inside their machine. The machines of that job reach
them, and no other does. So does any program that runs in one of those machines: what
listens there has to trust them, as it does without Sobras.

A model too large for one card is opened so, with the `ggml-rpc-server` of llama.cpp. Its
authors say that it is not safe for whoever can reach it. While such a model is open, another
account of one of those machines could reach it too: do not open one in a machine that you
share with people that you do not trust.

`sobras listen`, which measures the network, has no key. It moves zeros and
nothing else. Keep it open only while you measure.
