"""per_event.py <strace -f -ttt file>: system calls between 2 streamed updates, median pattern and mean counts."""
import re, sys, collections
rows = [l.split(None, 2) for l in open(sys.argv[1])]
main = rows[0][0]
def name(x):
    m = re.match(r'(\w+)\(', x)
    if not m: return None
    n = m[1]
    if n.startswith('epoll_') and 'wait' in n: return n + ('(0)' if re.search(r'\], \d+, 0(, NULL, 8)?\)', x) else '(sleep)')
    if n == 'futex': return n + (' wake' if 'WAKE' in x else ' wait')
    return n
at = [i for i, (p, t, x) in enumerate(rows) if x.startswith('recvfrom(')]
seqs = collections.Counter(); total = collections.Counter(); n = 0
for a, b in list(zip(at, at[1:]))[60:900]:
    s = tuple(('' if rows[i][0] == main else 'other: ') + name(rows[i][2]) for i in range(a, b) if name(rows[i][2]))
    seqs[s] += 1; total.update(s); n += 1
print(n, 'events'); [print(f'{v / n:.3f}', k) for k, v in total.most_common()]
for s, k in seqs.most_common(4): print(k, s)
