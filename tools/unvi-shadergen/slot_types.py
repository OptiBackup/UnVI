"""Descriptor type of each table slot, per title shader, from a round's unvi.log.

The console reads a table slot by position whatever its type; Windows needs the
type the title's root declares there. Rejected-pipeline warnings name both shaders
and the root's table ranges, e.g. `root=[0x... t2x1/space1,b0x1/space1,t0x16/space100,...]`.
Writes `<stage>-<length>-<fnv> <slot>...` lines: per table slot its title
register as `t2:1` (type, register, space), or `?` where roots disagree. Usage: slot_types.py unvi.log... > slot_types.txt
"""
import re
import sys

PAIR = re.compile(r'\[(1-\S+) (2-\S+)\] root=\[0x[0-9a-f]+ ([^\]]*)\]')


def slots(ranges):
    """Types of the first table's slots, from the title's own ranges (space < 100)."""
    first = ranges.split(' | ')[0]
    out = []
    for item in first.split(','):
        m = re.match(r'([tbus])(\d+)x(\d+)/space(\d+)', item)
        if not m or int(m.group(4)) >= 100:
            continue
        kind, register, count, space = m.group(1), int(m.group(2)), int(m.group(3)), int(m.group(4))
        out += [f'{kind}{register + i}:{space}' for i in range(count)]
    return out


types = {}
for path in sys.argv[1:]:
    with open(path, encoding='utf-8', errors='replace') as log:
        for line in log:
            m = PAIR.search(line)
            if not m:
                continue
            seen = slots(m.group(3))
            for shader in (m.group(1), m.group(2)):
                known = types.setdefault(shader, list(seen))
                for i, kind in enumerate(seen):
                    if i >= len(known):
                        known.append(kind)
                    elif known[i] != kind:
                        known[i] = '?'
for shader in sorted(types):
    print(shader, ' '.join(types[shader]) or '-')
