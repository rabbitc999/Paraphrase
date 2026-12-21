# Python standard library cheat sheet (stable reference)

Generated programs may use only the Python standard library. This is a compact reminder of common APIs; it is not a full manual. Do not import third-party packages.

## sys / builtins

- `sys.stdin.read()` — read all input until EOF (preferred for whole-input programs).
- `sys.stdin.readline()` — one line including the trailing `\n`.
- `input()` — one line without the trailing newline; raises `EOFError` at EOF.
- `sys.stdout.reconfigure(encoding="utf-8")` — required before printing non-ASCII on Windows.
- `sys.argv` — command-line arguments; `--self-test` is reserved by the harness.
- `print(*values, sep=" ", end="\n", flush=False)` — note the exact `end`.
- `int`, `float`, `str`, `bool`, `list`, `dict`, `set`, `tuple`, `range`, `len`, `sum`, `min`, `max`, `sorted`, `enumerate`, `zip`, `any`, `all`, `abs`, `round`, `pow`, `divmod`.
- `int(x, base)` / `int("0x10", 16)` for parsing; `f"{x:.2f}"` for fixed-point formatting.

## Numeric

- `math`: `gcd`, `lcm`, `isqrt`, `floor`, `ceil`, `sqrt`, `log`, `log2`, `log10`, `sin`, `cos`, `pi`, `e`, `inf`, `nan`.
- `fractions.Fraction`, `decimal.Decimal` for exact arithmetic (only if the source needs it).
- `//` floors toward negative infinity; `int(a / b)` truncates toward zero. Preserve the source's choice.

## Collections / iteration

- `collections`: `defaultdict`, `Counter`, `deque`, `OrderedDict`, `namedtuple`.
- `itertools`: `product`, `permutations`, `combinations`, `chain`, `accumulate`, `groupby`, `islice`, `repeat`, `cycle`.
- `functools`: `reduce`, `lru_cache`, `cmp_to_key`, `partial`.
- `heapq`: `heappush`, `heappop`, `heapify`, `nsmallest`, `nlargest`.
- `bisect`: `bisect_left`, `bisect_right`, `insort`.

## Strings / text

- `str`: `split`, `rsplit`, `splitlines`, `join`, `strip`, `replace`, `startswith`, `endswith`, `find`, `index`, `count`, `format`, `zfill`, `ljust`, `rjust`, `center`, `upper`, `lower`, `title`.
- `f"{value}"` calls `str(value)`; `f"{value!r}"` calls `repr(value)`.
- `string`: `ascii_lowercase`, `ascii_uppercase`, `digits`, `punctuation`, `Template`.
- `re`: `match`, `search`, `findall`, `finditer`, `sub`, `split`, `compile`.
- `json`: `loads`, `dumps`, `load`, `dump` (note `ensure_ascii=False` when emitting non-ASCII literally).

## Data / time

- `datetime`: `date`, `datetime`, `timedelta`, `strftime`.
- `time`: `time`, `perf_counter`, `sleep` — deterministic behavior requires a fixed source seed; do not invent randomness.
- `random`: `seed`, `randint`, `choice`, `shuffle`, `sample` — preserve exact source calls and seeding.
- `os`, `pathlib`, `shutil`, `subprocess` — only if the source explicitly uses them.

## Determinism rules

- Do not add randomness, wall-clock reads, environment-dependent behavior, file or network I/O that the source does not have.
- Do not change iteration order of dicts/sets if output depends on it.
- Keep the same numeric types: `str(32.0) == "32.0"`, `str(32) == "32"`.
