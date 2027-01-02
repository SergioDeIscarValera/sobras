# Sobras

One place to send heavy work, made of the computers you already have.

A gaming PC, two old laptops and a mini server are weak one by one. Sobras
splits work into pieces and gives each machine the pieces it can finish:
renders, mathematics, AI, or any program that can be split.

It does not turn four small graphics cards into a big one. A home network is
thousands of times slower than local memory, and no software changes that.

## Status

Early. Machines join a pool, run commands and send back their files, on Linux
and Windows. They render Blender scenes, do functions over a range of numbers, and
train a model each.
[ROADMAP.md](ROADMAP.md) has the plan, and the number that closes each step.

There is no release: build it with [Rust](https://rustup.rs), a C compiler and
`cargo build --release`. It is one file, and it needs nothing installed.

## Make a pool

One machine keeps the queue. It prints its key:

```bash
sobras serve
```

Each machine that will work calls it, and waits to be approved:

```bash
sobras join 192.168.1.20 4b543db9...   # the next time, `sobras join` is enough
```

Back on the first one:

```bash
sobras machines                        # who is here, and who asks to come in
sobras approve cc500d39
sobras run --each 1..300 --input primes.py -- python3 primes.py {}
```

The command runs once for each item, in an empty folder with its inputs. What it
prints comes out in the order of the items, and the files it makes land where you
are, or in `--to`. The programs it needs have to be on the machines: one that
lacks them says so, and the others do its part.

Nobody has to say how much a piece takes. In each machine the first one runs alone,
and Sobras sees what threads and memory it uses, and whether it uses the graphics card.
Then it does as many at once as fit there. `--threads 4` says it by hand, and `--alone`
asks for one at a time.

- A piece does not go to a machine without memory for it. If the memory runs out all
  the same, some pieces are stopped before the system has to choose what to end, and
  done later or somewhere else.
- One that uses the graphics card runs alone: the memory of the card is not watched.
- A machine that dies has its pieces done by another. If it only lost the network, it goes
  on with them, and gives them back when it returns, unless another one ended first. What
  no other machine can do waits five minutes for it.
- A piece that fails is tried twice more, on another machine if there is one.
- A file travels once to each machine, however many pieces need it. One of 8 MB or
  more goes in parts, and the machines give them to each other on port 7629. If a
  firewall closes it in one of the two, the other is enough. A machine that is far gets
  them by several connections at once. What came of a file before its job ended waits ten
  minutes for the next one that wants it.
- Machines of the same house call each other by its network, though the pool was joined
  through a VPN. Nobody has to say it: the coordinator sees that their addresses are alike,
  and if that way fails they use the other. For the way to the coordinator, `sobras serve`
  has to listen in all its networks, as it does unless told otherwise.
- Files stay for other jobs in a fourth of the free disk, from 10 to 200 GB and never more
  than half. Past that the oldest ones go. `sobras join --room` says another limit, in GB.
- What travels between machines is packed with zstd if that makes it smaller.
- Work runs behind the programs of whoever uses the machine, and none starts on
  battery. `sobras join --when-idle` also waits for the keyboard to rest.
- `--on laptop,server` uses only those machines, by the names that `sobras machines` gives.
- If you stop `sobras run`, or the machine with the queue restarts, the job ends. If the
  network goes silent, `sobras run` has five minutes to come back. If its connection is
  closed, ten seconds, because that is also how it looks when somebody stops it.

### Train several models at once

Each machine does whole trainings, one after another. It does not make a single one
faster. Every machine needs its own Python with what the training uses, and says where:

```bash
sobras join --program torch=/home/me/venv/bin/python       # on Windows, torch=C:\venv\Scripts\python.exe
```

Put the options of each training in a line of a file, such as
`--out out/small --rank 8 --rate 2e-4`, and then:

```bash
sobras run --program torch --each @runs.txt --input train.py --input data \
    --skip '*.pyc' --skip '*/model.safetensors' -- train.py {words}
```

`{words}` are the options of the line, `--program` leaves out the machines that have no
`torch`, and `--skip` the files that are not worth bringing back. `--env NAME=VALUE` gives the
command a variable. `--follow` shows the last line that each one has printed, every few
seconds: Python keeps it for a while unless it has `--env PYTHONUNBUFFERED=1`. What a
training downloads stays on each machine if it goes to a folder of its own, as Hugging
Face does.

Two cards never give the same model to the last digit. Before you compare trainings of
different machines, do the same one on both and see how much they differ.

### Label rows with a large model

To distil a model, a large one says first what it would answer to each row, and that
takes as long as the training or longer.
[examples/distil/label.py](examples/distil/label.py) shares out the rows, and each machine
opens the model once, with as many bits as fit in its card:

```bash
sobras run --program torch --split 1..60000 --warm --input examples/distil/label.py \
    --input rows.jsonl -- label.py rows.jsonl --model Qwen/Qwen3-1.7B > labels.jsonl
```

If the cards open it with different bits, they do not say exactly the same. `--bits` after
the name of the file fixes them, and `--on` chooses the machines.

[examples/distil](examples/distil) has the rest: to train a small model several times with
those labels, join what each training learnt, and judge all of them, with one order.

### Work in several steps

To make the data, train with it and compare the results are commands that need each other.
Written in one file, one order does all of them:

```
# distil.steps
[label]
sobras run --program torch --split 1..60000 --warm --input label.py --input rows.jsonl
    -- label.py rows.jsonl --model Qwen/Qwen3-1.7B > labels.jsonl

[train] after label
sobras run --program torch --each @runs.txt --input train.py --input labels.jsonl --to runs
    -- train.py {words}

[judge] after train
python3 judge.py runs > table.txt
```

```bash
sobras steps distil.steps
```

A step begins when those before it are done, and those that do not need each other go at
once. A command of `sobras` uses the pool, and any other runs in this machine, without a
shell: only quotes and a last `> file` mean something. Run it again after a failure or a
change, and it does only what is needed. A step is done if nothing has changed in its
command, in the files and folders that the command names, in what it left in `--to` and
`> file`, and in what the steps before it made. So name there all that it reads, and give
each step a folder of its own. What is known is in `distil.steps.done`.

### If a work is cut

With `--keep FOLDER`, what each piece makes is kept there as soon as it ends, until all of
them are done. If the order is cut, or a piece fails, the same order does only what was
missing, and prints all of it:

```bash
sobras run --each @runs.txt --input train.py --keep kept --to runs -- train.py {words}
```

It is the same order if the command, its inputs, its variables and `--skip` are the same.
The list may change: a run that is added is the only one that is done. `compute`, `ask` and
`render` have it too, and the steps of a file always do it, in `distil.steps.cut`. Where the
disk allows, a file that is in both places takes the room of one.

A long piece that was in the middle starts again, unless it leaves something to go on from:

```bash
sobras run --each @runs.txt --input train.py --checkpoint 'checkpoint-*' --keep kept --to runs
    -- train.py {words}
```

What it leaves with those names is sent while it works. If its machine goes away, or the piece
fails, another one starts with those files in its folder. The command has to look for them
when it starts, and go on from there. With the trainer of Hugging Face, that is
`resume_from_checkpoint=True` if there is one, and `save_total_limit=1` sends only the last.
With `--keep`, they are also there if it is the order that is cut.

If the checkpoint says how much is done, the last pieces move so that all the machines end at
about the same time, and none waits for the slowest: seven trainings in four machines do not
leave one with nothing to do. The trainer of Hugging Face says it by itself, in
`trainer_state.json`. Any other command may write a number from 0 to 1 in a file called
`progress`, which has to be one of those that `--checkpoint` names.

While a piece uses a graphics card of NVIDIA, its driver is asked once a minute, and `sobras
run` and `sobras machines` say what slows it down without an error: a charger or a mode of
power that gives it little, the heat, or a driver that no longer answers. With checkpoints
that say how much is done, they also tell of a machine that goes much slower than it did.

A checkpoint is sent once nothing of it has changed for 3 seconds. To be sure that it is
whole, write it with another name and rename it at the end. They are not results: what is
wanted at the end needs another name.

### Programs that talk to each other

With `--team` each piece goes to another machine, all of them run at once, and each can call
the others:

```console
sobras run --team --each 0..3 --input solve.py -- python3 solve.py
```

The command listens in `127.0.0.1`, at the port `SOBRAS_PORT`. `SOBRAS_PORTS` has the ports
where it finds the others, `41873,35121,40077,38655`, also in `127.0.0.1`, and `SOBRAS_SEAT` is
its own place in that list, from 0. What goes between the machines is encrypted, and no port
has to be open for it: if a firewall does not let one call the other, the other one calls. Two
that are far use several connections at once.

With `--on` the pieces go to those machines in that order, and without it to the ones with
the most threads. If a piece fails or a machine goes away, all of them end, and none is tried
again. A program that finds the others by itself, at ports that nobody was told, cannot work
in this way.

### Ask a language model many things

Each machine needs the server of [llama.cpp](https://github.com/ggml-org/llama.cpp/releases),
in the build for its card. For an NVIDIA one that is CUDA: an RTX 3050 Ti answered 18.1
questions a second with it, and 13.6 with Vulkan. The GTX ones are the other way round: a
GTX 1660 Ti wrote 498 tokens a second with CUDA and 1124 with Vulkan. Each machine says where
it is, unless `llama-server` is in its PATH:

```bash
sobras join --program llama=/home/me/llama/llama-server
```

Then, with a model in GGUF and a file with a question in each line:

```bash
sobras ask Qwen3-1.7B-Q8_0.gguf questions.txt > answers.jsonl
```

The model goes to each machine the first time, and stays there. The answers come in the
order of the questions, a line of JSON for each. A line may also be a whole request of the
OpenAI chat API, with its own messages and options. Each machine answers 64 at once,
and gets another as soon as one ends; `--at-once` changes it.

### One address for the model of every machine

For programs that speak to the OpenAI API, this opens the model on every machine and
answers them all at one address:

```bash
sobras answer Qwen3-1.7B-Q8_0.gguf      # answering at http://127.0.0.1:8080/v1
```

It knows `/v1/chat/completions`, `/v1/completions` and `/v1/models`, and two more for sound. Each question goes to
the machine that should end it first, and to another one if that machine is lost; the header
`X-Sobras-Machine` says which one answered. A program that asks for a stream gets the
words as the model gives them. If the machine is lost in the middle of one, the stream ends
with an error: what another machine says would not fit with what was already read. If the
program leaves before the end, the model stops with that answer and takes another one.
A long conversation goes back to the machine that read it, which only reads what is new.

Several models can be at the same address, each with the name of its file, and a request
says which one it wants in `model`:

```bash
sobras answer Qwen3-1.7B-Q8_0.gguf Qwen3-4B-Q4_K_M.gguf
```

Each machine keeps open those that fit in its card together. The largest has the memory that
the others leave, so its context is shorter than alone. If they do not fit, the one that
nobody has asked for longer is closed, and with more models than room they take turns: each
change takes what the model takes to open, 3 to 12 seconds on an integrated card. How much a
model takes is only known once it was open, so the first questions may see some change.
A question goes where its model is open, or to a machine that changes, if that is sooner.

A model may also be a folder, if it needs more than one file. What lets it see or hear is
the file `mmproj-*.gguf` that comes next to it, and a file `options` may have more words for
its server, like `-c 8192`. Its name is the one of the folder:

```bash
sobras answer Qwen3-1.7B-Q8_0.gguf SmolVLM2-500M/ Qwen3-ASR-0.6B/ Kokoro-82M/
```

With a model that can, a question has images in its messages, `/v1/audio/transcriptions`
writes what a sound says, and `/v1/audio/speech` says a text, in `wav`:

```bash
curl http://127.0.0.1:8080/v1/audio/speech -H 'Content-Type: application/json' \
    -d '{"model": "Kokoro-82M", "input": "Nobody waits for the slow one."}' -o said.wav
curl http://127.0.0.1:8080/v1/audio/transcriptions -F model=Qwen3-ASR-0.6B -F file=@said.wav
```

Images are made by another program, the server of
[stable-diffusion.cpp](https://github.com/leejet/stable-diffusion.cpp/releases). Each machine
says where it is with `--program sd=/home/me/sd/sd-server`, and the model goes after `--images`:

```bash
sobras answer Qwen3-1.7B-Q8_0.gguf --images sdxs/
curl http://127.0.0.1:8080/v1/images/generations -H 'Content-Type: application/json' \
    -d '{"model": "sdxs", "prompt": "a red bicycle", "size": "512x512"}'
```

It gives each image in base64, and `/v1/images/edits` changes one that is sent. If the model
is in several files, `options` says which is which: `--diffusion-model flux.gguf --vae ae.sft`.
It is also the place for the steps of the model, `--steps 4 --cfg-scale 1`.

What is sent may have up to 16 MB, and a sound 256. A sound of more than 40 seconds is cut
where there is silence, and the machines share out the parts. For that it has to be a WAV of
16 bits, or the machine of the address needs `ffmpeg`. It is not cut if the answer has to
say when each thing was said. A long text to say is cut between sentences, if the request
says which `voice`: without it, each part could have another one. An image is made by one
machine.

For other machines to ask, say where to listen and a key, which they give as the one of
the API. It travels without encryption, so do this only in a network that you trust:

```bash
SOBRAS_API_KEY=a-long-secret sobras answer model.gguf --listen 0.0.0.0:8080
```

#### A model too large for one card

If no card has room for a model, `sobras answer` asks the machines how much they can lend, how
fast their memory is and how far they are from each other, and says what it will do. With numbers made up for the example:

```
Qwen3-32B-Q4_K_M.gguf takes 18.4 GiB, and no card has room for it: desk, laptop, tower open it together
  for one question, about 9.1 tokens a second
  desk alone, with a part in its memory: about 3.3 tokens a second
```

The layers go to as few cards as it takes, and the address is the same. If one machine alone
would be faster, with what does not fit in its ordinary memory, it says so and each machine
opens the model alone. Those numbers are an estimate, from the memory that is read for each
token and the distance. More machines give room, and not speed: the layers work one after
another, and each token goes to every machine and back.

The machines have to be of the same version of llama.cpp, with the `ggml-rpc-server` that
comes in its builds next to `llama-server`. They do nothing else for as long as the model is
open. Each one keeps the layers that it was given, those of the last model only, so the next time
they do not travel. A machine without memory or disk for a model is left out of it. If one goes
away, the questions that were waiting end with an error, and the others open the model again, if
they can. Its context is short, some 4000 tokens between all the questions, because the layers
take the room: a folder with `--ctx-size` in its `options` asks for more.

The models stay in memory until you stop it. A machine that gets other work closes its
model, and opens it again for the next question that it has to answer.

### A range of numbers

```bash
sobras run --split 1..12e6 --join sum --input count.py -- python3 count.py {from} {to}
```

It shares out the numbers from 1 to 12 million, both with them. Nobody says how large
the pieces are: each machine starts with very little, and then gets what it does in a few
seconds, and less near the end so that all of them end together. `{from}` and `{to}` are
the first number and the last of a piece.

`--join` puts together what the pieces print, each number with those in its place: `sum`,
`min` or `max`. Whole numbers are exact. The last digits of the others may change from
one time to the next, because the pieces are never the same. Without `--join`, what they
print comes out in the order of the range. If a piece fails there is no result.

### A function, on every graphics card and processor

```wgsl
// kernels/collatz.wgsl has a faster one
fn value(n: u64) -> u32 {
    var x = n;
    var steps = 0u;
    while x > 1lu {
        if (x & 1lu) == 0lu { x = x >> 1u; } else { x = 3lu * x + 1lu; }
        steps++;
    }
    return steps;
}
```

```bash
sobras compute collatz.wgsl 1..1e12                # the sum of all of them
sobras compute collatz.wgsl 1..1e12 --join max
```

A kernel is a function of a number, in [WGSL](https://www.w3.org/TR/WGSL/) with numbers of
64 bits. Every card of every machine does its part, NVIDIA, AMD or Intel, on Linux or
Windows, with the driver it already has. A machine without a card for it does it with its
processor, and so does one whose own card is less than ten times faster than its threads:
both at once. A mistake in the kernel is told before it is sent.

It gives back `u32`, `i32`, `u64`, `i64`, `f32` or `f64`. A sum of whole numbers is always
exact. Many Intel cards have no `f64`, and leave a kernel that uses it to the processor,
which does not do `f16`, nor a few functions such as `refract` or `pack4x8snorm`.

### To catch wrong results

A machine that is too hot, or with bad memory, may give a wrong number and not know it.
With `--check 5`, 5 % of what each machine does is done by another one too, and compared.
If they differ a third one decides, or both do it again if there is none. The one that was
wrong gets no more pieces, and is named at the end: what it did alone may be wrong as well.
It works in `run` and in `compute`, and numbers with decimals may differ in 1 part in 10000,
because each card rounds in its own way.

`sobras join` works while its window is open. It does not install itself yet.

## Render with Blender

```bash
sobras render scene.blend --to frames              # every frame of the scene
sobras render scene.blend --frames 1..48 --input textures
sobras render scene.blend --to frames --video scene.mp4
```

It renders on the machines that have the same version of Blender, and says which
stay out. Each one uses its graphics card if Cycles can, and opens the scene once. With
a card and memory to spare it tries two frames at once, and goes on so if it is faster.
Pack the textures in the scene, or keep them in a folder next to it and send it with
`--input`. If one is missing it says so before the first frame.
Bake the simulations first: each frame may go to another machine, and `sobras render`
stops if it finds one that is not baked.

`--video` puts the images together at the speed of the scene, with the Blender of the
machine where you ask. It has no sound, and OpenEXR images come out without the look
of the scene.

A machine finds the Blender in its PATH, or in Program Files on Windows. For another
one: `sobras join --blender /path/to/blender`.

## Measure your machines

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
