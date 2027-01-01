# Roadmap

Sobras turns a pile of unrelated computers into one place to send heavy work.
Linux and Windows, NVIDIA, AMD and Intel, desktops and laptops, all in one pool.

It does not merge several GPUs into one: a home network is thousands of times
slower than local memory. It splits work into pieces, and gives each machine
the pieces it can finish.

## The number that matters

    efficiency = pool throughput / sum of each machine's throughput alone

Each milestone closes on a measurement, taken on real machines. The targets
below are goals set before any code exists. When a measurement proves one
wrong, change it here and say why.

After each milestone comes a round only to spend less: time, processor, memory
and messages, measured before and after with `tools/measure_pool.py`. The next
milestone waits for it.

## Design

- **One binary, `sobras`.** The same file is agent, coordinator and command line.
- **Agents pull work.** A fast machine asks more often. A slow one never holds
  the rest back.
- **A file travels once.** Files are addressed by hash, and a machine never
  fetches one twice. The large ones also go between machines.
- **Nobody says what a piece takes.** The first one in each machine is measured, and
  then as many run at once as fit. Pieces of one thread, given without a word: 160 of
  them on two Linux machines went from 128 to 14 s, and 60 on a Windows one from 126
  to 25. Saying the threads by hand takes 13 and 23. Pieces that grew without warning
  up to 2.5 GB, sixteen at once with a limit of 7 GB, all ended well, and the system
  had to end none. The memory of a graphics card is not watched yet.
- **Any machine can vanish.** A laptop lid closes, its pieces go to another.
- **Every machine has its own key.** This software runs code remotely, so
  nothing joins without approval and all traffic is encrypted.

### Four ways to run a piece of work

| Kind | For | Speed | Portability |
|---|---|---|---|
| Engine | Blender, llama.cpp, FFmpeg | That of the engine | Where the engine runs |
| Native | A program built per platform | Full | One build per platform |
| GPU kernel | A function for each number of a range, with Vulkan | Full: no slower than CUDA by hand | Most GPUs |
| WebAssembly | Small portable jobs | Slower than native | Everywhere, sandboxed |

### Languages

| Layer | Language | Reason |
|---|---|---|
| Agent, coordinator, network | Rust | No garbage collector, one binary, Linux and Windows, direct calls to C and Vulkan |
| GPU kernels | WGSL, run with Vulkan | This is where the heavy work happens |
| CPU kernels | Rust with SIMD, then C | AVX2 or AVX-512, chosen at run time |
| Hot spots | Assembly | Only when a profile shows the compiler left speed behind |

Blood was considered. It is pre-alpha, promises no compatibility before 1.0,
its Windows support is experimental and its cryptography is unaudited. It can
be tried later on an isolated kernel, against the Rust version.

## Milestones

### 0. Know the machines

`sobras bench` detects and measures CPU, GPU, memory and disk, and the network
between two machines.

- [x] Builds for Linux and Windows from one codebase
- [x] Detects NVIDIA, AMD and Intel GPUs
- [x] Writes one comparable report per machine

**Closes when** one Linux and one Windows machine have both reported.

### 1. One pool

Machines join with a key, pull commands, and return results and files.

- [x] Join, approve and revoke a machine
- [x] Queue, retries and file transfer by hash
- [x] Limits per machine: pause on battery, or while somebody is using it

**Closes when** a machine is switched off mid-job and the result is still
complete. Targets: under 5 ms of overhead per piece on a wired network, and
under 30 MB of memory for an idle agent.

### 2. Render

`sobras render scene.blend` spreads frames over the pool with Blender.

- [x] Same Blender version checked on every machine
- [x] A scene opened once on each machine, and frames given one by one. The plan
      was to give more frames at a time to fast machines, to load less often.
      Blender now stays open, so nothing is loaded twice, and a machine that dies
      loses one frame
- [x] The last frames left to the fast machines, when a slow one would be late
- [x] Progress, and a finished sequence at the end
- [x] Refuses a scene with a simulation that is not baked: its frames would come
      out wrong, and nobody would know
- [x] A video at the end, if it is asked for
- [x] Machines send each other the scene, instead of all asking the coordinator.
      48 MB to two machines, 2 MB/s from the coordinator and 11 between them, went
      from 40 to 23 s, and from 22-28 to 5.5 s if one of the two had it
- [x] The next piece is sent before the last one ends, to hide a slow network

**Closes at** 85 % efficiency on a real animation. Measured with 100 frames in
EEVEE at 1080p, on two Linux and one Windows machine, one of them four times
slower than the others: 90 % by the clock, 87 % without counting the start.

The round to spend less took it to 100 %, and to 107 % with 240 frames. More than
all of them alone is possible because a graphics card waits while Blender prepares
the next frame, and now a second Blender uses it then.

### 3. Mathematics

Parameter sweeps, simulations and searches, on CPU and GPU.

- [x] Split a range or a list, and combine the results
- [x] One kernel for every graphics card. The plan was a CUDA version and a Vulkan one.
      Written once and run with Vulkan, on an NVIDIA card it does 1.78e9 numbers a
      second of `kernels/collatz.wgsl`, and the same function by hand in CUDA 1.60e9;
      3.92e10 and 3.83e10 of an integral in `f32`. So there is no CUDA version
- [x] The same kernel on the processor, as machine code made on the spot. In
      `kernels/collatz.wgsl` it does as many as the same function in C with `gcc -O3`
      (94 % on one thread, 98 % on 16). In a short function in `f32` it does 25 %, because
      gcc does several numbers at once and this does not. Next to a card of its own it is used only if it adds something:
      in `f64`, 40 % more on a laptop and 23 % on a desktop. WebAssembly was in the
      plan for portable kernels, and one in WGSL already goes to every machine
- [x] The same piece run on two machines, to catch wrong results. With 5 % of the work
      compared, three machines took 7 % more time. One of them was made to add 1 to a
      third of its pieces: the first comparison caught it, and it got no more work

**Closes at** 85 % efficiency, with each kernel within 10 % of a hand-tuned
program on the same single machine. Measured with `kernels/collatz.wgsl` on two Linux
and one Windows machine, one of them ten times slower: 3.44e9 numbers a second
together, and 3.46e9 adding up what each one does alone: 99 %. **Closed**, except for
short functions of floats on a machine without a card, that are far from that 10 %.

Other programs share out a range too. Lean proved that every number up to 400000
reaches 1 by the rule of Collatz, in 290 theorems made on the three machines and
joined in one: 36 minutes of processor in 1 minute and 56 seconds.

### 4. AI, training

Several trainings at once, a whole one on each machine: the variants of a model, or the
same one with several seeds. Their weights never cross the network while they learn.

- [x] Each machine says where its own Python is, and jobs ask for it by name
- [x] Each run with its own options, and only the files that are wanted come back
- [x] See how a long run goes before it ends
- [ ] A run that is cut goes on from its last checkpoint, on any machine
- [ ] Warn when runs to be compared go to cards that calculate in a different precision
- [x] The rows of a dataset labelled by a large model on every machine. Two cards of
      different age and precision labelled 77.0 rows a second together, and 76.0 adding
      what each one does alone. Of the 20 likeliest tokens of a row they agree on 19
- [x] A machine that loses the network for a while goes on with its training
- [ ] One training on several machines, that agree only now and then. A first try, with
      two workers imitated on one card that did half of the steps each and averaged
      8 times, was right in 426 of 600 questions, and the usual training in 441, with a
      loss of 0.710 against 0.675. It would take half the time and is worse, so it is
      not promised. Tried once, and with one setting

**Closes when** the trainings of a real project, shared out, give the same quality as on
the machine that did them alone, at 85 % efficiency.

### 5. AI, many requests

One address, compatible with the OpenAI API, in front of every machine.

- [x] llama.cpp opened and closed on each machine, with as much context as fits its card
- [x] One address, which gives each request to the fastest machine that has room
- [x] Batch jobs over thousands of prompts
- [ ] Several models at one address, each request to a machine that has it in memory
- [x] Answers that come word by word

**Closes at** 80 % efficiency on a batch job. Reached: 97 % with three graphics cards, of
NVIDIA and AMD, on Linux and Windows. They answered 1900 questions in 92.8 s, 20.5 a second,
and 21.1 adding what each one does alone, with the time to open the model included.

### 6. AI, models too large for one machine

Layers of one model spread over several machines.

- [ ] llama.cpp RPC inside the encrypted channel: upstream calls it fragile and
      insecure, so it is never exposed to the network
- [ ] Layers placed by memory, speed and latency
- [ ] Refuses, with the reason, when the network makes it pointless

**Closes when** a model that fits on no single machine answers, with its
tokens per second published. The gain is size, not speed. Wired machines only.

### 7. Anything

- [ ] Rust and Python libraries: `pool.map(function, data)`
- [ ] Jobs made of steps that depend on each other
- [ ] Containers, where the machine supports them

**Closes when** a job nobody planned for runs without changing Sobras.

### 8. For other people

- [ ] Web panel with machines, jobs and live efficiency
- [ ] Installers, signed updates and macOS
- [ ] Documentation, and published benchmarks

**Closes when** somebody else builds a pool with the documentation alone.
