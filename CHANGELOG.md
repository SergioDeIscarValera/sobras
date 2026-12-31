# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/) and the versions follow [SemVer](https://semver.org/).

## Unreleased

- `sobras serve`, `join`, `machines`, `approve` and `revoke` make a pool of machines that know each other by key.
- `sobras run` spreads a command over the pool, once for each item, and brings back what it prints and the files it makes. Machines may die in the middle.
- `sobras bench` measures the processor, memory, disk and graphics cards of a machine, on Linux and Windows, and writes a report.
- `sobras listen` and `sobras bench --peer` measure the network between two machines.
- `sobras compare` puts reports side by side and adds them up.
