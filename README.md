# Sobras

One place to send heavy work, made of the computers you already have.

A gaming PC, two old laptops and a mini server are weak one by one. Sobras
splits work into pieces and gives each machine the pieces it can finish:
renders, mathematics, AI, or any program that can be split.

It does not turn four small graphics cards into a big one. A home network is
thousands of times slower than local memory, and no software changes that.

## Status

Early. Nothing is distributed yet: the first milestone measures the machines.
[ROADMAP.md](ROADMAP.md) has the plan, and the number that closes each step.

## Measure your machines

There is no release yet: build it with [Rust](https://rustup.rs) and
`cargo build --release`. It is one file, and it needs nothing installed besides
the driver of the graphics card.

```bash
sobras bench                          # on each machine: writes sobras-<host>.json
sobras compare sobras-*.json          # side by side, and all together
```

To measure the network between two of them:

```bash
sobras listen                         # on one, only for as long as you measure
sobras bench --peer 192.168.1.20      # on the other, with the address of the first
```

A report takes about 20 seconds. Close what else is running: it says when the
processor was busy. It cannot tell for a graphics card, and a browser is enough to
take most of an integrated one.

## Licence

[MIT](LICENSE)
