"""What the steps of a distillation share: read the rows, open the models and score the options.

A row is {"text": ..., "options": ["A", "B"], "answer": "B"}: a text that is ready for the
model, the words that may come after it, each of a single token, and the right one.
"""

import json
import os
import sys

import torch
from transformers import AutoModelForCausalLM, AutoTokenizer

# The part of a card that may be taken. On Windows, what does not fit goes to the ordinary
# memory without an error, and everything is many times slower.
MOST = 0.92


def card(cpu=False):
    """Where to calculate, and with which numbers. A card that only imitates bf16 is faster,
    and exact, in f32."""
    if not torch.cuda.is_available():
        if not cpu:
            sys.exit("there is no graphics card for PyTorch")
        return "cpu", torch.float32
    torch.cuda.set_per_process_memory_fraction(MOST)
    native = torch.cuda.is_bf16_supported(including_emulation=False)
    return "cuda", torch.bfloat16 if native else torch.float32


def read(path, tokenizer, longest):
    """The rows with their tokens, without those that are too long."""
    rows = []
    with open(path, encoding="utf-8") as file:
        for line in file:
            row = json.loads(line)
            row["ids"] = tokenizer.encode(row["text"], add_special_tokens=False)
            options = [tokenizer.encode(one, add_special_tokens=False) for one in row["options"]]
            if any(len(one) != 1 for one in options):
                sys.exit(f"an option is not a single token: {row['options']}")
            row["tokens"] = [one[0] for one in options]
            row["right"] = row["options"].index(row["answer"])
            if len(row["ids"]) <= longest:
                rows.append(row)
    return rows


def batches(rows, most, rng=None):
    """Numbers of rows of about the same length, as many together as `most` tokens. With a
    source of chance, in another order."""

    def length(at):
        return len(rows[at]["ids"]) + (rng.random() * 20 if rng else 0)

    all_, batch = [], []
    for at in sorted(range(len(rows)), key=length):
        if batch and len(rows[at]["ids"]) * (len(batch) + 1) > most:
            all_.append(batch)
            batch = []
        batch.append(at)
    all_ += [batch] if batch else []
    if rng:
        rng.shuffle(all_)
    return all_


def score(model, rows, device):
    """What the model says of every token after each text, and of each option: those that a
    row does not have are as unlikely as it gets."""
    width, options = (max(len(row[name]) for row in rows) for name in ("ids", "tokens"))
    ids, mask = torch.zeros(2, len(rows), width, dtype=torch.long).unbind()
    tokens = torch.zeros(len(rows), options, dtype=torch.long)
    missing = torch.ones(len(rows), options, dtype=torch.bool)
    for at, row in enumerate(rows):
        ids[at, width - len(row["ids"]) :] = torch.tensor(row["ids"])
        mask[at, width - len(row["ids"]) :] = 1
        tokens[at, : len(row["tokens"])] = torch.tensor(row["tokens"])
        missing[at, : len(row["tokens"])] = False
    ids, mask = ids.to(device), mask.to(device)
    said = model(input_ids=ids, attention_mask=mask, logits_to_keep=1, use_cache=False)
    said = said.logits[:, -1].float()
    return said, said.gather(1, tokens.to(device)).masked_fill(missing.to(device), -1e9)


def open_model(name, revision, adapters, kind):
    """A model with what several trainings changed in it: the average of their adapters, which
    takes no more room or time than one of them."""
    from safetensors.torch import load_file

    model = AutoModelForCausalLM.from_pretrained(name, revision=revision, dtype=torch.float32)
    layers = dict(model.named_modules())
    for folder in adapters:
        with open(os.path.join(folder, "adapter_config.json"), encoding="utf-8") as file:
            config = json.load(file)
        part = config["lora_alpha"] / config["r"] / len(adapters)
        weights = load_file(os.path.join(folder, "adapter_model.safetensors"))
        for key, down in weights.items():
            if key.endswith(".lora_A.weight"):
                up = weights[key.replace("lora_A", "lora_B")].float()
                layer = key.removeprefix("base_model.model.").removesuffix(".lora_A.weight")
                layers[layer].weight.data += part * (up @ down.float())
    return model.to(kind).eval()


def tokens_of(name, revision):
    return AutoTokenizer.from_pretrained(name, revision=revision)
