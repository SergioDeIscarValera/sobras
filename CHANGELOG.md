# Changelog

The format follows [Keep a Changelog](https://keepachangelog.com/) and the versions follow [SemVer](https://semver.org/).

## Unreleased

- `sobras serve`, `join`, `machines`, `approve` and `revoke` make a pool of machines that know each other by key.
- `sobras run` spreads a command over the pool, once for each item, and brings back what it prints and the files it makes. Machines may die in the middle.
- Each machine sees the threads and the memory that the pieces of a job use, and does as many at once as fit. If memory runs out it stops some, and they are done again later. A model that does not fit for a moment is opened again in that machine a minute later. `--threads` says it by hand, and `--alone` asks for one at a time.
- What travels between machines is packed with zstd, chunk by chunk, if that makes it smaller.
- Machines give each other the parts of a large file, instead of all asking the coordinator for all of it.
- A large file reaches a machine that is far by several connections at once. If its job ends half way, the next one that wants it goes on from there.
- Machines that are in the same house call each other by its network, though they joined the pool through a VPN.
- Each machine keeps files of past jobs in a fourth of its free disk, from 10 to 200 GB and never more than half, and `sobras join --room` says another limit.
- `sobras render` renders the frames of a Blender scene on every machine that has the same version, each with its graphics card if it has one. Blender opens the scene once on each. It stops if a file is missing or a simulation is not baked. `--video` puts the images together at the end. A machine with a graphics card does two frames at once if it measures that it is faster.
- `sobras run --split 1..1e12` shares out a range of numbers in pieces that fit what each machine does in a few seconds, and `--join sum`, `min` or `max` puts together what they print.
- `--on` runs or renders only on the machines that it names.
- `sobras compute kernel.wgsl 1..1e12` does a function for every number of a range on all the graphics cards of the pool, and joins the values. The processor does it where there is no card for it, or next to one that is not much faster.
- `--check 5` in `run` and `compute` has 5 % of the work of each machine done by another one too, and says which one is wrong if they differ.
- `sobras run --warm` keeps a command open between one piece and the next, which may print for whoever asked with `@sobras print`.
- `sobras join --program torch=/path/to/python` gives a name to a program of a machine, and `sobras run --program torch` uses the one of each. `{words}` gives the command several arguments from one item, `--env` a variable, and `--skip` leaves out files that are not wanted.
- `sobras run --follow` shows the last line that each piece has printed, while it runs.
- A machine that loses the network goes on with its work, and gives it back when it returns. So does `sobras run`, if the network is silent for less than five minutes.
- `sobras steps work.steps` does the steps of a file, each one a command that may need others. Those that are done and have not changed are not done again.
- `--keep FOLDER` in `run`, `compute`, `ask` and `render` keeps what is done, and if the work is cut or a piece fails, the same order does only what was missing. The steps of a file do it by themselves.
- `sobras run --checkpoint 'checkpoint-*'` sends what a long piece leaves while it works, and if its machine goes away another one goes on from there. If the checkpoints say how much is done, the last pieces move between machines so that all end together.
- `sobras run` and `sobras machines` tell what slows a graphics card of NVIDIA down without an error: little power, heat or a driver that does not answer. On Windows, the commands of the pool ask for the full speed of the processor.
- `sobras run --team` runs each piece on another machine, all at once, and lets their programs call each other through the encrypted channel, without opening a port.
- `sobras ask model.gguf questions.txt` answers many questions with a language model on every machine that has the llama.cpp server. One that has nothing left takes what a slower one would end later.
- `sobras answer model.gguf` answers as the OpenAI API does, at one address, with the model open on every machine. The words come as the model gives them, for who asks for a stream, and the model stops with an answer if who asked for it leaves. With several models, each request says which one it wants, and a machine keeps open those that fit in its card together. A conversation goes back to the machine that has read it.
- `sobras answer` opens a model that fits in no card with its layers over several machines, if that is faster than the best one alone, and says how fast it will be. If one goes away it looks for another, and a machine without room for it is left out.
- A model for `sobras answer` may be a folder, with what lets it see or hear and its own options. The address takes images in the questions, writes what a sound says at `/v1/audio/transcriptions`, and says a text at `/v1/audio/speech`. Long sounds and long texts are shared out by parts.
- `sobras answer --images model` also makes images at `/v1/images/generations`, and changes one at `/v1/images/edits`, on the machines that have the server of stable-diffusion.cpp.
- An input that is a link to a file is sent with the name of the link, as Hugging Face keeps its models, and the links to files in a folder are sent too.
- `examples/distil` distils a model with the whole pool in one order: labels, several trainings that go on from their checkpoints, their average, and a table of who is better.
- `sobras run` says if the graphics cards of a job do not calculate in the same precision, because trainings made in them are not to be compared.
- On Linux, the commands that the pool runs can be told to end by what started them, as `timeout` and `kill` do.
- `sobras bench` measures the processor, memory, disk and graphics cards of a machine, on Linux and Windows, and writes a report.
- `sobras listen` and `sobras bench --peer` measure the network between two machines.
- `sobras compare` puts reports side by side and adds them up.
