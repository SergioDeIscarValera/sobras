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

## What comes next

In this order. The numbers of the milestones are only their names. Much of each one can be
done without the machines of the pool, so that their time goes to measure.

| | Without them | With them |
|---|---|---|
| 5. Many requests | Done | The round to spend less, a burst over the network, and every kind at once |
| 4. Training | Checkpoints, care of the card | A whole distillation through the pool |
| 6. Large models | The encrypted channel, the plan of layers, two agents on one machine | Tokens per second, by cable and by wifi, and a large model of each kind |
| **v0.1.0** | The first release, with all of the above | Installed from nothing on each system |
| 7. Agents | Jobs that go on alone, the MCP server | An agent that uses the pool for a real job |
| 8. For other people | Installers, the panel | Somebody else's machines |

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
- [x] A machine that is far gets them by up to 12 connections. 30 MB to a Windows one at
      17-30 ms, with the tuning of its network turned off, went from 1.8 MB/s to 3.7-5.8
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
- [x] Jobs made of steps that depend on each other, written in one file: make the data, label
      it, train, join, judge. A step that is done is not done again
- [x] Of a work that was cut, or a step of it, only the pieces that were missing. To keep
      them took from 1 to 5 % more with 8000 pieces that do nothing but a small file
- [x] A run that is cut goes on from its last checkpoint, on any machine. By hand, a cut lost
      up to 145 minutes. Two checkpoints of 240 MB in half a minute took under a second of
      processor in the machine that worked and 1 MB more of memory, and the run ended in the
      same time. Tried with a command that imitates a training, on one machine
- [x] The last runs move to the machines that end first, from their checkpoint, and none waits
      for the slowest. Simulated, not measured yet: in 120 pools made at random, of 2 to 5
      machines, the time went from 82 % of the best possible to 94 %, and in the worst of
      them from 59 to 84 %
- [x] What slows a machine and gives no error is seen and said. By hand these cost the most:
      a small charger, that left a card at a third of its speed; Windows, that put the work
      on a slow core or the laptop to sleep; and a driver that was updated on its own, and
      stopped a card for 2 hours and 40 minutes. Tried with an imitation of the program that
      asks the driver, not yet with a card in trouble
- [ ] On a laptop with Windows that is locked, the work stays on the fast cores. It is asked
      for, and nobody has measured if that is enough
- [x] Warn when runs to be compared go to cards that calculate in a different precision. By the
      generation that the driver says, and not tried yet with the cards
- [x] The rows of a dataset labelled by a large model on every machine. Two cards of
      different age and precision labelled 77.0 rows a second together, and 76.0 adding
      what each one does alone. Of the 20 likeliest tokens of a row they agree on 19
- [x] A machine that loses the network for a while goes on with its training
- [x] A whole distillation in one order, in `examples/distil`: label, train with several seeds,
      average and judge. Cut in the middle of a checkpoint and resumed, a training of 12 steps
      on the processor learnt the same to the last digit shown, 0.00 % apart, as the script that
      was used by hand, which was not cut. The labelling was not tried: it needs a card
- [ ] One training on several machines, that agree only now and then. A first try, with
      two workers imitated on one card that did half of the steps each and averaged
      8 times, was right in 426 of 600 questions, and the usual training in 441, with a
      loss of 0.710 against 0.675. It would take half the time and is worse, so it is
      not promised. Tried once, and with one setting

**Closes when** a real distillation goes from its data to the judged model with one order,
with the quality it had by hand, at 90 % efficiency in its trainings, and nobody copies a
file or watches a queue. By hand, on four laptops, seven trainings took 10 hours of card in
2 hours and 55 minutes: 86 %. If a run could not move from one machine to another, 87 % would
be the most that those seven allow. The same data and seed
on two cards were right in 1720 and 1714 questions of 2387, a difference that proves
nothing, but each variant is compared with a reference of its own machine.

### 5. AI, many requests

One address, compatible with the OpenAI API, in front of every machine.

- [x] llama.cpp opened and closed on each machine, with as much context as fits its card
- [x] One address, which gives each request to the fastest machine that has room
- [x] Batch jobs over thousands of prompts
- [x] Several models at one address, each request to a machine that has it in memory. With
      two on a single machine, asked without a pause, both were answered: 72 tokens a second
      between them, and from 65 to 76 with one alone. The one that waited its turn took up
      to 49 s
- [x] Several models open in the same card, if they fit, so that none waits. With two in one
      machine, asked without a pause, they went from 68 to 111 tokens a second between them,
      and the longest wait from 40 to 8 s. With three, to write something, say it and hear it
      went from 22 s each time to 7, because none is opened again. What a model takes cannot
      be told from its file: a voice of 258 MB took 2 GB. So the first time it is measured
- [x] A conversation goes back to the machine that has it in memory, unless another one
      would end before. With two workers in one machine, six conversations that began with
      some 750 tokens read nothing twice. The longest wait after the first answer went from
      23-30 s to 6, and all of them from 52-66 s to 45-48
- [x] Answers that come word by word
- [ ] Every kind of model at the same address, each asked as in the OpenAI API and tested with
      real ones. llama.cpp already does all but the last:
  - [x] Questions about an image
  - [x] Sound into text. A long one is cut where there is silence, and shared out. In one
        machine, 9 and a half minutes took 25 s, with 1 % of the words wrong. The engine alone
        had not ended in 60 s with the whole of it
  - [x] Text into speech. A long one is shared out by sentences
  - [x] Text into images, and changes to an image, with stable-diffusion.cpp. In one machine,
        94 % of the images a second that its server makes when it is asked by hand

**Closes at** 80 % efficiency on a batch job. Reached: 97 % with three graphics cards, of
NVIDIA and AMD, on Linux and Windows. They answered 1900 questions in 92.8 s, 20.5 a second,
and 21.1 adding what each one does alone, with the time to open the model included. That was
Qwen3 1.7B in 8 bits, chosen because it fits a card of 4 GB.

In its round to spend less, three cards, an RTX 4060, an RTX 3050 Ti and a GTX 1660 Ti, answered
2400 of those questions in 40.7 s, 59.0 a second, and 58.5 adding what each one does alone. The
server burnt 10 cores to wait for the card, and now 1.5; and it filled the memory of a machine
with what it had read, until it was stopped, and now it does not grow.

With Qwen3 4B in 4 bits the three answered 2400 questions in 70.6 s, 34.0 a second, and 32.7 adding
what each one does alone. Of a card of 4 GB the server left 1 GB free, and part of the model stayed
out of it: with half of that it went from 3.5 to 12.5 answers a second. And a model that did not
finish arriving before its job ended was brought from the beginning in the next one, so the
fastest card answered nothing in two jobs. Now the next job goes on from where it was.

Two laptops in the same house, in a pool joined through a VPN, now call the coordinator and each
other without it. By wifi, a file of 400 MB to both took 62 s by the VPN, and 48 and 58 s so.

Each other kind was asked without a pause for some tens of seconds, in each of those three
machines alone and then in all of them, by the same address:

| Answers a second | Together | Adding each one alone |
|---|---|---|
| Questions about an image | 16.9 | 16.3 |
| Small images made | 13.7 | 12.1 |
| Sound into text | 24.5 | 26.9 |
| Text into speech | 1.7 | 4.5 |

Speech is the one that is wrong, for two reasons. The fastest card gave no answer, because its
machine had no memory left for a moment, its server was stopped, and it was left out of all the
job. What took it is not known. Now it has to lack for 3 s, only the ordinary memory counts on
Windows and not that of the card, and the machine tries again after a minute. And its engine
says one text at a time, whatever it is told: the pool took the time of the last of a line for
what a lone one takes, and gave too few to the fast machines. That is corrected, and only
simulated: with 16 texts at once in three machines that work so, from 73 to 98 % of the most
that they can, and with 6 from 88 to 96 %.

What is left is to know it better. A GTX 1660 Ti gives 1124 tokens a second in the
benchmark of llama.cpp, and from 590 to 700 in its server. The benchmark does not count the
questions that come in, which cost as much as what is written. And this card works by blocks of
64: to write 16 words at once takes 58 ms, and 64 take 57. The options of the server that were
tried changed nothing: the ways to choose a word, the size of the batch and the cache.
It also has to be measured with long questions, and a burst over the network.
Each other kind is measured on its own, against what each machine does alone, and then all of
them at once: a card that makes an image must not leave without an answer whoever chats.

### 6. AI, models too large for one machine

Layers of one model spread over several machines, with the RPC of llama.cpp, which comes in
its builds for Linux.

- [x] That RPC inside the encrypted channel: upstream calls it a proof of concept, fragile
      and insecure, so it listens only inside each machine. `sobras run --team` does it for any
      program. Between a Linux machine and a Windows one that lets no call in, at 17-47 ms, a round
      trip takes what the network takes, and 6.1 MB/s go and 7.7 come. By hand, a model of 0.5 GB
      cut in half between the two opened in 72 s instead of the 134 of a single connection, and
      wrote 12.7 tokens a second
- [x] Layers placed by memory, speed and latency: as few cards as it takes, by the time that
      each token would take in them and on the way
- [ ] The weights travel once. At 2 MB/s, 20 GB take almost three hours. Each machine keeps what
      it was given, but llama.cpp only keeps the tensors of more than 10 MB, and the model
      goes whole to the one that answers. Those 10.5 GB went to it at 21 MB/s, twice what a
      plain copy took, and once each one had its part it opened in 46 s instead of 150
- [x] Says before it starts how fast it will go, and refuses, with the reason, when one
      machine alone would do better with what does not fit in its ordinary memory. In a trial with
      0.5 GB over two machines at 20-30 ms, it said 11.8 tokens a second and gave 11.9-12.5. The
      model fits in any card: the two were told that theirs was smaller and their memory slower.
      With one of 10.5 GB that fits in none, over cards of 8 and 4 GB at 3 ms, the two wrote
      10.3 tokens a second and the best alone 8.3: 24 % more, when it expected 22 %. With eight
      questions at once they were even, 18.6 and 20.1. With less of each card left free they wrote
      14.8, when it expected 12.4, and 32.6 with eight at once. A small model that guesses ahead made it slower, 5.5: it
      was right one time of five
- [x] The same address as milestone 5. When what lent a card was killed it was seen in 3 s,
      and the model opened again by itself
- [ ] Every kind here too: a large model that reads images and sound, a large one that makes
      images, and one that speaks. What makes images comes in parts that work one after another,
      so it may be enough to put each part on a machine, and no layer has to be cut. The
      builds of its engine do not bring what uses the card of another machine, so it cannot be
      cut with them. For each kind, it says what was gained, or that it is not worth it

**Closes when** a model of about 20 GB, that fits on no single card of the pool, answers
faster than the best machine does alone with part of it in its ordinary memory. If it
does not, that is published too, and the milestone closes as not worth it. The gain is
size, not speed: each token crosses the network once for each machine, so 20 ms of distance
are a ceiling of 50 tokens a second with one other machine, and less with more.

### 7. Agents

After v0.1.0. Whoever sends the work may be a program, and may leave.

- [ ] A job goes on without whoever sent it: see it, read it and stop it later, from any
      machine that may send. Today it ends with the command that sent it
- [ ] `sobras mcp`: any agent that speaks MCP sees the machines, sends work, follows it and
      gets what it made. A long job gives back its number at once
- [ ] An agent may do only what its owner wrote down: these programs, these folders, this
      much time. Everything else asks first
- [ ] What each job took, in time of each machine and in electricity where the card says it
- [ ] Rust and Python libraries: `pool.map(function, data)`

**Closes when** an agent that was only told what it wants finds out what the pool has,
uses it for a real job, and leaves nothing running.

### 8. For other people

- [ ] Web panel with machines, jobs and live efficiency
- [ ] Installers, signed updates and macOS
- [ ] Documentation, and published benchmarks

**Closes when** somebody else builds a pool with the documentation alone.

### Not decided

- `sobras search`: many candidates are tried for a little time each, the worst are left, and
  the rest get more. For the options of a training, or the numbers of a simulation
- Containers, where the machine supports them
