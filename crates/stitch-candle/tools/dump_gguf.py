import re
import sys

import gguf

r = gguf.GGUFReader(sys.argv[1])
for k, f in r.fields.items():
    if k in ("tokenizer.ggml.tokens", "tokenizer.ggml.scores", "tokenizer.ggml.token_type", "tokenizer.ggml.merges"):
        print(k, len(f.data))
        continue
    try:
        v = f.contents()
    except Exception:
        v = "?"
    print(k, str(v)[:300])
print("tensors", len(r.tensors))
seen = set()
for t in r.tensors:
    m = re.sub(r"blk\.\d+\.", "blk.N.", t.name)
    if m in seen and "blk.N" in m:
        continue
    seen.add(m)
    print(t.name, t.tensor_type.name, list(t.shape))
