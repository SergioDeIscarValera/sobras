"""Teaches a small model to answer as a large one does, which has scored the rows before.

    sobras run --program torch --each @seeds.txt --input train.py --input models.py \\
        --input labels.jsonl --checkpoint 'checkpoint-*' --to runs \\
        -- train.py labels.jsonl --model Qwen/Qwen3-0.6B {words}

It learns from the scores of the large one and from the right answer, and changes only an
adapter (LoRA). Every few minutes it leaves how it is, and goes on from there if it finds it:
so the same training may begin in a machine and end in another.
"""

import argparse
import glob
import math
import os
import random
import shutil
import time

import torch
import torch.nn.functional as F
from models import batches, card, read, score, tokens_of
from peft import LoraConfig, get_peft_model, get_peft_model_state_dict, set_peft_model_state_dict
from transformers import AutoModelForCausalLM

LAYERS = ["q_proj", "k_proj", "v_proj", "o_proj", "gate_proj", "up_proj", "down_proj"]

parser = argparse.ArgumentParser()
parser.add_argument("rows")
parser.add_argument("--model", required=True)
parser.add_argument("--revision", help="the same version in every machine")
parser.add_argument("--out", required=True)
parser.add_argument("--seed", type=int, default=0)
parser.add_argument("--epochs", type=int, default=1)
parser.add_argument("--rate", type=float, default=2e-4)
parser.add_argument("--rank", type=int, default=32)
parser.add_argument("--teacher", type=float, default=0.5, help="how much of it is the large model")
parser.add_argument("--heat", type=float, default=2.0, help="above 1, what is unlikely counts more")
parser.add_argument("--trust", action="store_true", help="imitate it also where it is wrong")
parser.add_argument("--batch", type=int, default=4096, help="tokens at once")
parser.add_argument("--longest", type=int, default=1024, help="longer rows are left out")
parser.add_argument("--every", type=float, default=300, help="seconds between checkpoints")
parser.add_argument("--thrifty", action="store_true", help="with less memory, and slower")
parser.add_argument("--cpu", action="store_true", help="only to try it")
options = parser.parse_args()

device, kind = card(options.cpu)
torch.manual_seed(options.seed)
tokenizer = tokens_of(options.model, options.revision)
model = AutoModelForCausalLM.from_pretrained(
    options.model, revision=options.revision, dtype=kind
).to(device)
model = get_peft_model(
    model,
    LoraConfig(
        r=options.rank, lora_alpha=options.rank, task_type="CAUSAL_LM", target_modules=LAYERS
    ),
)
rows = read(options.rows, tokenizer, options.longest)
# The order is all that depends on chance, so the same seed gives the same one again.
chance = random.Random(options.seed)
todo = [batch for _ in range(options.epochs) for batch in batches(rows, options.batch, chance)]
learnt = [weight for weight in model.parameters() if weight.requires_grad]
adam = torch.optim.AdamW(learnt, lr=options.rate, weight_decay=0.01)


def pace(step):
    """Slow for a twentieth of the way, and then less and less."""
    return min(1, (step + 1) / (0.05 * len(todo) + 1)) * (
        0.5 + 0.5 * math.cos(math.pi * min(1, step / len(todo)))
    )


rate = torch.optim.lr_scheduler.LambdaLR(adam, pace)
mixed = torch.autocast(device, kind, enabled=kind != torch.float32)


def leave(step):
    """It gets its name when it is whole, and only then the one before goes."""
    before = glob.glob("checkpoint-*")
    shutil.rmtree("unfinished", ignore_errors=True)
    os.makedirs("unfinished")
    state = {
        "model": get_peft_model_state_dict(model),
        "adam": adam.state_dict(),
        "rate": rate.state_dict(),
        "step": step,
    }
    torch.save(state, "unfinished/state.pt")
    with open("unfinished/progress", "w", encoding="utf-8") as file:
        file.write(f"{step / len(todo):.4f}")
    os.rename("unfinished", f"checkpoint-{step}")
    for folder in before:
        shutil.rmtree(folder, ignore_errors=True)


def resume():
    """The step to go on from."""
    found = sorted(glob.glob("checkpoint-*"), key=lambda name: int(name.split("-")[1]))
    for folder in reversed(found):
        path = os.path.join(folder, "state.pt")
        if os.path.exists(path):
            state = torch.load(path, map_location=device, weights_only=True)
            set_peft_model_state_dict(model, state["model"])
            adam.load_state_dict(state["adam"])
            rate.load_state_dict(state["rate"])
            return state["step"]
    return 0


def save_memory():
    """It forgets what it can calculate again. The result is the same."""
    model.enable_input_require_grads()
    model.gradient_checkpointing_enable()


def learn(batch):
    with mixed:
        said, mine = score(model, batch, device)
    large = torch.full_like(mine, -1e9)
    for at, row in enumerate(batch):
        large[at, : len(row["scores"])] = torch.tensor(row["scores"], device=device)
    right = torch.tensor([row["tokens"][row["right"]] for row in batch], device=device)
    heat = options.heat
    imitate = F.kl_div(F.log_softmax(mine / heat, 1), F.softmax(large / heat, 1), reduction="none")
    imitate = imitate.sum(1) * heat**2
    answer = F.cross_entropy(said, right, reduction="none")
    # Where the large one is wrong it has nothing to teach.
    knows = [options.trust or row["scores"][row["right"]] == max(row["scores"]) for row in batch]
    part = options.teacher * torch.tensor(knows, device=device, dtype=torch.float32)
    (part * imitate + (1 - part) * answer).mean().backward()
    return imitate.mean().item(), answer.mean().item()


first = resume()
print(f"{len(rows)} rows, {len(todo)} steps, from {first}", flush=True)
model.train()
start = left = time.time()
if options.thrifty:
    save_memory()
for step in range(first, len(todo)):
    batch = [rows[at] for at in todo[step]]
    try:
        imitate, answer = learn(batch)
    except torch.OutOfMemoryError:
        if options.thrifty:
            raise
        options.thrifty = True
        print("it does not fit: with less memory, and slower", flush=True)
        adam.zero_grad(set_to_none=True)
        torch.cuda.empty_cache()
        save_memory()
        imitate, answer = learn(batch)
    torch.nn.utils.clip_grad_norm_(learnt, 1.0)
    adam.step()
    rate.step()
    adam.zero_grad(set_to_none=True)
    if (step + 1) % 50 == 0:
        speed = (step + 1 - first) / (time.time() - start)
        print(
            f"step {step + 1} of {len(todo)}, {imitate:.3f} from the large one and {answer:.3f} "
            f"from the answer, {speed:.2f} a second",
            flush=True,
        )
    if time.time() - left > options.every and step + 1 < len(todo):
        leave(step + 1)
        left = time.time()
model.save_pretrained(options.out)
print(f"done in {time.time() - start:.0f} s", flush=True)
