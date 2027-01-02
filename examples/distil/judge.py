"""What a model answers to rows that it has never seen, in one line of JSON.

    judge.py test.jsonl --model Qwen/Qwen3-0.6B NAME [ADAPTER...]

With several adapters it answers with their average.
"""

import argparse
import json

import torch
from models import batches, card, open_model, read, score, tokens_of

parser = argparse.ArgumentParser()
parser.add_argument("rows")
parser.add_argument("--model", required=True)
parser.add_argument("--revision")
parser.add_argument("--batch", type=int, default=4096, help="tokens at once")
parser.add_argument("--cpu", action="store_true", help="only to try it")
parser.add_argument("name")
parser.add_argument("adapters", nargs="*")
options = parser.parse_args()

device, kind = card(options.cpu)
rows = read(options.rows, tokens_of(options.model, options.revision), 1 << 20)
model = open_model(options.model, options.revision, options.adapters, kind).to(device)
chosen = [0] * len(rows)
with torch.inference_mode():
    for batch in batches(rows, options.batch):
        best = score(model, [rows[at] for at in batch], device)[1].argmax(1).tolist()
        for at, option in zip(batch, best, strict=True):
            chosen[at] = option
right = [int(option == row["right"]) for option, row in zip(chosen, rows, strict=True)]
print(json.dumps({"model": options.name, "right": right}))
