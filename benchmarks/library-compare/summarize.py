"""Median and range per metric: python3 summarize.py results.csv"""
import sys,collections,statistics as st
d=collections.defaultdict(list)
for l in open(sys.argv[1]):
    p=l.strip().split(",")
    if p[-1]=="ok": continue
    try: d[tuple(p[:3])].append(float(p[3]))
    except ValueError: print("?",l)
for k,v in sorted(d.items()): print(f"{' '.join(k):52s} med {st.median(v):9.2f}  [{min(v):.2f} - {max(v):.2f}] n={len(v)}")
