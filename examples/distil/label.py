"""What a large model says of each row, to teach it to a small one: distillation.

    sobras run --program torch --split 1..60000 --warm --input label.py --input rows.jsonl \\
        -- label.py rows.jsonl --model Qwen/Qwen3-1.7B > labels.jsonl

Each row of the file is {"text": ...}. It comes out with the tokens that the model finds
most likely after the text and their log-probabilities, or with its answer if --answer says
how many tokens it may have. If the row has "options", a list of words of a single token, it
comes out with the score of each. The model stays open from one piece to the next.
"""

import argparse
import json
import sys
import traceback

import torch
from transformers import AutoConfig, AutoModelForCausalLM, AutoTokenizer, BitsAndBytesConfig

ENOUGH, WASTE = 1024, 1.15
# The part of a card for all, and for the model. On Windows, what does not fit in the card goes
# to the ordinary memory without an error, and everything is many times slower.
MOST, WEIGHTS = 0.92, 0.75

parser = argparse.ArgumentParser()
parser.add_argument("rows")
parser.add_argument("--model", required=True)
parser.add_argument("--revision", help="the same version in every machine")
parser.add_argument("--adapter", help="what another training changed in it")
parser.add_argument(
    "--bits", type=int, choices=[4, 8, 16], help="of each weight: if not said, as many as fit"
)
parser.add_argument("--top", type=int, default=20, help="tokens to keep of each row")
parser.add_argument("--answer", type=int, default=0, metavar="TOKENS")
parser.add_argument("--longest", type=int, default=2048, help="tokens that are read of a row")
parser.add_argument("--batch", type=int, default=16384, help="tokens at once, if they fit")
options = parser.parse_args()


def say(text):
    sys.stdout.write(f"@sobras {text}\n")
    sys.stdout.flush()


if not torch.cuda.is_available():
    say("unable there is no graphics card for PyTorch")
    sys.exit()

# A card that only imitates bf16 is faster, and exact, in f32.
native = torch.cuda.is_bf16_supported(including_emulation=False)
tokenizer = AutoTokenizer.from_pretrained(options.model, revision=options.revision)
tokenizer.padding_side = "left"
tokenizer.pad_token = tokenizer.pad_token or tokenizer.eos_token
kind = torch.bfloat16 if native else torch.float32
torch.cuda.set_per_process_memory_fraction(MOST)


def most_bits():
    with torch.device("meta"):
        config = AutoConfig.from_pretrained(options.model, revision=options.revision)
        weights = AutoModelForCausalLM.from_config(config).num_parameters()
    room = torch.cuda.get_device_properties(0).total_memory * WEIGHTS
    whole = weights * (2 if native else 4)
    return 16 if whole < room else 8 if weights < room else 4


bits = options.bits or most_bits()
small = {
    16: None,
    8: BitsAndBytesConfig(load_in_8bit=True),
    4: BitsAndBytesConfig(
        load_in_4bit=True,
        bnb_4bit_quant_type="nf4",
        bnb_4bit_use_double_quant=True,
        bnb_4bit_compute_dtype=kind,
    ),
}[bits]
print(f"the model is open with {bits} bits", file=sys.stderr, flush=True)
model = AutoModelForCausalLM.from_pretrained(
    options.model,
    revision=options.revision,
    dtype=kind,
    quantization_config=small,
    device_map={"": 0},
)
if options.adapter:
    from peft import PeftModel

    model = PeftModel.from_pretrained(model, options.adapter)
    # In weights of few bits it would be lost when they are rounded.
    model = model.merge_and_unload() if bits == 16 else model
model.eval()
with open(options.rows, encoding="utf-8") as file:
    rows = file.readlines()


def batches(texts):
    """Rows of about the same length together: the short ones are filled up to the longest,
    and that takes as long as if it were text. ENOUGH tokens already keep a card busy."""
    batch, real = [], 0
    for index in sorted(range(len(texts)), key=lambda index: len(texts[index])):
        length = len(texts[index])
        filled = length * (len(batch) + 1)
        wasted = real >= ENOUGH and filled > (real + length) * WASTE
        if batch and (filled > options.batch or wasted):
            yield batch
            batch, real = [], 0
        batch.append(index)
        real += length
    if batch:
        yield batch


def ask(texts, choices):
    inputs = tokenizer.pad({"input_ids": texts}, return_tensors="pt").to("cuda")
    if options.answer:
        made = model.generate(**inputs, max_new_tokens=options.answer, do_sample=False)
        made = made[:, inputs["input_ids"].shape[1] :]
        return [{"answer": text} for text in tokenizer.batch_decode(made, skip_special_tokens=True)]
    last = model(**inputs, logits_to_keep=1, use_cache=False).logits[:, -1].float()
    if choices[0]:
        return [
            {"scores": [round(row[token].item(), 4) for token in tokens]}
            for row, tokens in zip(last.cpu(), choices, strict=True)
        ]
    values, tokens = last.log_softmax(-1).topk(options.top)
    values = [[round(value, 4) for value in row] for row in values.tolist()]
    return [
        {"tokens": row, "logprobs": known}
        for row, known in zip(tokens.tolist(), values, strict=True)
    ]


@torch.inference_mode()
def label(first, last):
    some = [json.loads(row) for row in rows[first - 1 : last]]
    texts = [row["text"] for row in some]
    texts = tokenizer(texts, truncation=True, max_length=options.longest)["input_ids"]
    words = [row.get("options", []) for row in some]
    choices = [
        [tokenizer.encode(word, add_special_tokens=False)[0] for word in row] for row in words
    ]
    pending = list(batches(texts))
    while pending:
        batch = pending.pop()
        try:
            answers = ask([texts[index] for index in batch], [choices[index] for index in batch])
        except torch.OutOfMemoryError:
            if len(batch) == 1:
                raise
            # It does not fit in this card: from now on, half as much.
            options.batch = max(1, options.batch // 2)
            half = len(batch) // 2
            pending += [batch[:half], batch[half:]]
            torch.cuda.empty_cache()
            continue
        for index, answer in zip(batch, answers, strict=True):
            some[index] |= answer
    for row in some:
        say("print " + json.dumps(row))


say("ready")
for line in sys.stdin:
    try:
        first, _, last = json.loads(line)["item"].partition("..")
        label(int(first), int(last or first))
        say(0)
    except Exception:
        traceback.print_exc()
        say(1)
