# Distil a model with the pool

A large model scores the options of each row, a small one learns from those scores on every
machine, with a different seed in each, and the average of all of them is judged on rows that
none has seen. One order does it, and again after a cut or a change it does only what is
missing:

```bash
sobras steps distil.steps
```

1. Each machine needs Python with `torch`, `transformers` and `peft`, and `bitsandbytes` if
   the large model does not fit in its card with 16 bits. It joins with
   `--program torch=/path/to/python`.
2. Write `rows.jsonl`, to learn from, and `test.jsonl`, to judge. A row in each line:
   `{"text": "Question: ...\nOptions: YES, NO\nAnswer: ", "options": ["YES", "NO"], "answer": "NO"}`.
   The text goes to the models as it is, so it has to have the marks of a chat if they expect
   them. Each option has to be a single token. Rows of about the same length together are
   labelled sooner.
3. In `distil.steps`, change `ROWS` for how many there are, and `LARGE` and `SMALL` for the
   models. In `seeds.txt` there is a training in each line, and in `models.txt` what is judged:
   a name, and the trainings to average.

`table.txt` says how many rows each one got right, and if it is really better or worse than the
first one. A training leaves a checkpoint every 5 minutes, and if its machine goes away
another one goes on from there.

To save the average as a model:

```python
import torch
from models import open_model, tokens_of

adapters = ["runs/seed-1", "runs/seed-2"]
open_model(SMALL, None, adapters, torch.bfloat16).save_pretrained("small")
tokens_of(SMALL, None).save_pretrained("small")
```
