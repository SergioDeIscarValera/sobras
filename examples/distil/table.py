"""How many rows each model got right, and whether the first one is really worse or better.

    python3 table.py answers.jsonl

Two models answer the same rows, so what counts is where they differ. The interval is where
95 of 100 differences would be if the rows were others of the same kind.
"""

import json
import random
import sys

TIMES = 2000

with open(sys.argv[1], encoding="utf-8") as file:
    models = [json.loads(line) for line in file]
first, chance = models[0], random.Random(0)
count = len(first["right"])
print(f"{'':16} right of {count}      against {first['model']}")
for model in models:
    right = model["right"]
    line = f"{model['model']:16} {sum(right):6} {sum(right) / count * 100:6.1f} %"
    if model is not first:
        differ = [mine - other for mine, other in zip(right, first["right"], strict=True)]
        each = sorted(sum(chance.choices(differ, k=count)) for _ in range(TIMES))
        low, high = (each[int(TIMES * part)] / count * 100 for part in (0.025, 0.975))
        verdict = "better" if low > 0 else "worse" if high < 0 else "no proven difference"
        line += f"  {sum(differ) / count * 100:+5.1f} [{low:+.1f}, {high:+.1f}]  {verdict}"
    print(line)
