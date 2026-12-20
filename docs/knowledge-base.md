# Knowledge base: evidence runs, coverage, claims and statuses

For a decompiled program (a [binary-export](binary-export.md) corpus), the knowledge base says
**what we know, how we know it, and what we have not checked**. This page covers
**evidence runs**, the **coverage join**, and **claims** with their **statuses** (see
[Claims and statuses](#claims-and-statuses)). An evidence run records what the program
actually executed under an emulator; Callimachus joins the runs with the static code map and
the imported [facts](facts.md) and reports, per routine and per **basic block**, what was
reached and what is static-only.

Coverage is per block, not only per routine: a routine can run on every frame of every run
while one of its branches never executes. Routines in **player-facing** subsystems list their
static-only blocks in the report.

Callimachus never runs an emulator. A separate capture tool writes one folder per run;
Callimachus **ingests** those folders. Nothing here calls an LLM or makes a network call.

```bash
calli kb runs add prog runs/w-items-run runs/boot-run
calli kb build prog --config kb.json
calli kb report prog
calli kb show prog blocks.static-only --player-facing
calli kb seeds prog --out seeds.json
```

## Evidence run format 1

One folder per run. Every file is ASCII with LF line endings. Addresses are lowercase `0x`
plus six hex digits (eight above 24 bits). **Frames count from power-on**: frame 1 is the
first emulated frame.

`run.json`:

```json
{
  "format": 1,
  "kind": "coverage-run",
  "id": "w-items-run",
  "system": "toy16",
  "cpu": "toycpu",
  "cartridge": {"sha256": "<64 hex>"},
  "tools": {"emulator": "emu 1.0", "driver": "toy", "capture": "capture 0.1.0"},
  "source": {"mode": "power-on|script|scenario",
             "script": {"name": "x.json", "sha256": "..."},
             "scenario": {"id": "w-items", "sha256": "...", "start_point": "stage-start", "start_frame": 900}},
  "frames": 21000,
  "code_range": ["0x000000", "0x3fffff"],
  "min_pc": "0x000200",
  "watch": [{"id": "var.flow", "address": "0xff0010", "size": 1, "state": true},
            {"id": "input", "address": null, "size": 1, "state": false}],
  "pokes": [{"address": "0xff0200", "size": 2, "value": "0x1234", "first": 901, "last": 1500,
             "source": "script|invincible", "variables": ["var.dead"]}],
  "truncated": null,
  "files": {"coverage.jsonl": {"sha256": "...", "bytes": 123}, "edges.jsonl": {...},
            "states.jsonl": {...}, "timeline.jsonl": {...}}
}
```

- `source.script` and `source.scenario` may be `null`. `tools`, `source` and `min_pc` are
  recorded by the capture tool but not used by the join.
- `truncated` is `null` or `{"frame": F, "reason": "..."}`. `frame` is optional (a row cap may stop
  capture without one) and `reason` is free text. A truncated run's recorded observations are
  still true; only absence in it means less, so a block that is static-only while a resolved run
  was truncated is flagged ("a run was truncated: ...") in the report.
- `files` must list the four data files below and may list more (a golden trace); every
  listed file's hash is verified, extra names are otherwise ignored.
- `input` is a pseudo-variable: the mask of buttons held during the frame, bit i for
  `up down left right a b c start`.
- A run with `pokes` is **poked**: something wrote memory during it. The report counts poked
  runs separately.

The data files (`.jsonl` keys in the order shown):

| File | Line | Meaning |
|---|---|---|
| `states.jsonl` | `{"state":K,"values":{"var.flow":4}}` | a state is the tuple of the `state: true` watched values |
| `timeline.jsonl` | `{"first":F,"last":L,"state":K,"values":{...every watched id...}}` | contiguous segments; a new one starts when any watched value changes |
| `coverage.jsonl` | `{"pc":"0x002158","state":K,"frames":n,"first":F,"last":L}` | `pc` is an executed instruction's address; `frames` is the number of frames in state K in which it executed |
| `edges.jsonl` | `{"from":"0x00215c","to":"0x002534","first":F}` | distinct pairs of consecutively executed instructions (so sequential pairs too); across an interrupt, `from` is the interrupted instruction |

### Verification

At build time every registered run is read and verified. A run that fails is **unresolved**,
is excluded from every count, and is listed with its reason:

| Reason | When |
|---|---|
| `missing: <file>` | the folder, `run.json`, or a listed file (or one of the four data files) is absent |
| `unsupported format N` / `unsupported kind "K"` | `format` is not 1 / `kind` is not `coverage-run` |
| `cartridge differs` | `cartridge.sha256` differs from the corpus config's `cartridge_sha256` |
| `corpus has no program hash` | the corpus config has no `cartridge_sha256` |
| `hash mismatch: <file>` | a listed file's sha256 or byte size differs from `files` |
| `malformed: <file>:<line>` | a data line does not parse (`malformed: run.json: …` for the run file) |
| `id differs: run.json says "X"` | the folder's run id changed since it was registered |

## Config (format 1)

A local JSON file passed to `calli kb build --config`:

```json
{"format": 1,
 "player_facing_topics": ["weapons", "pickups", "lives", "movement"],
 "program_spaces": ["rom"],
 "states": [
   {"name": "play", "when": {"var": "var.flow", "eq": 4}},
   {"name": "respawn-pre-roll", "when": {"all": [{"var": "var.flow", "eq": 4}, {"var": "var.dead", "ne": 0}]}}
 ]}
```

- `player_facing_topics`: routines with any of these topics are player-facing.
- `player_facing_exempt` (optional): variable fact ids whose reads and writes never make a
  routine player-facing, for widely shared state such as a global timer. The report lists them
  as `exempted from player-facing`.
- `program_spaces` (optional, default `["rom"]`): fact address spaces that lie in the program
  image, for the byte classes below.
- `states`: named states. `any` is reserved (observed in any state); names must be unique.
- Unknown top-level keys are ignored (later formats add some).

Validation errors name the config file, the JSON path and the reason, and stop the build:
`kb.json: $.states[1].when.all[1].var: `var.deaf` is not a variable fact`.

### Conditions

- composites: `{"all":[c...]}`, `{"any":[c...]}`, `{"not":c}` (each the only key);
- leaves: `{"var": ID, OP: V}` with exactly one `OP`: `eq ne lt le gt ge` (integer), `in`
  (list of integers), `bits_set` / `bits_clear` (integer mask: all mask bits set / all clear);
  `{"var":"input","held":"b"}` tests one button. Integers may be written `"0x…"`.

`ID` is the fact id of a `variable` fact. It resolves through the fact's `data.address`
(masked with the corpus `address_mask`) to the run's `watch` entry with the same masked
address, or to the `input` entry. Conditions are evaluated per run **state** K against the
values in `states.jsonl`, so the variable must be watched with `state: true`. A run that does
not watch a variable a condition needs (or watches it only outside the state) **cannot
evaluate** it: the run contributes nothing to that named state, and the run list says why
(`does not watch var.dead`, `watches var.dead but not as part of the state`).

## The coverage join

`calli kb build <corpus> --config FILE` loads the code map from the bundle, the current facts,
the static graph (`reads`, `writes`, `uses_table` edges), the config and every registered run,
and computes a snapshot. Everything is deterministic: sorted collections, no timestamps.
"First `(run, frame)`" is the earliest frame, ties broken by run id.

### Blocks

- A block is **reached** when its `start` pc executed in at least one resolved run; otherwise
  it is **static-only**.
- Without `blocks.jsonl`, each routine counts as one block spanning its ranges, and the report
  says `blocks: not in bundle`.
- A pc inside a block other than its start, in a block whose start never executed, is an
  **entered mid-block** review item: block, the earliest such pc, its run and first frame.
- Per block, for `any` and each named state: number of runs, total frames, first `(run, frame)`.

### Routines

- **Reached** if any of its blocks is reached; **static-only** otherwise. **Unreached** is 0
  in this version.
- Whether it has C (`decompile_ok`).
- **Entered from**: edges into its entry address from outside the routine (its ranges and
  blocks), up to 8, earliest first. An edge whose source is an **interrupted instruction** is
  not a call: it is left out of *entered from* and of the calling routines, and a routine
  entered only that way is marked **entered by interrupt**. The capture format records an
  interrupt as an edge from the interrupted instruction to the handler's entry, so the rule
  needs the code map: the routine must have been discovered as a vector target (`discovered_by`
  holds `vector`) and the source must be an instruction that is not the last of its basic block
  (a control transfer ends a block). With no block list, or an interrupt that lands on a block's
  last instruction, the edge cannot be told from a call and counts as one.
  When the corpus has static `calls` edges, the rule is stricter and simpler for a vector-target
  routine: an entering edge is a call only if a `calls` edge runs from the source routine to it;
  otherwise it is an interrupt entry. A corpus with no `calls` edge at all falls back to the
  instruction test above.
- Runs that executed any of its blocks, and how many of those were poked.

### Hidden code

- Executed pcs inside the run's `code_range` that lie in no block (with pseudo-blocks: in no
  routine's range) are grouped into **regions**: sorted pcs, a new region when the gap to the
  previous pc exceeds `0x20` bytes.
- Each region records its lowest pc, pc count, runs, first `(run, frame)`, **entered from** (the
  `from` of edges whose `to` lies in the region and whose `from` does not; up to 8, earliest
  first) and **where**: `inside routine X's range, not in its blocks: needs review`, or
  `outside every routine`. An edge enters a region when its `from` is not one of the region's
  executed hidden pcs (the region's span can hold known code merged across gaps).
- Regions inside a routine's range are **review items**, not hidden code: the decompiler does
  not force them, so `kb seeds` skips them and the headline hidden count excludes them.
- Its **seed** address is the `to` of the earliest entering edge, else its lowest pc.
- Pcs outside `code_range`, or at or above the program size when it is known, are listed
  separately as **executed outside the program image**. They are never hidden code and never
  seeds.

### Dispatch observations

For each code table (`code-pointers`, `code-offsets`, `branch`) with `targets`, index i is
**observed** when an edge `from -> targets[i]` exists whose `from` lies in a routine listed in
the table's `readers` **and** the index is unambiguous: its target appears only once in the
table, the routine at that target is not also entered from code that does not read the
table (a direct call), and the readers enter that target from **one instruction only**. An edge
from a reader to a table target can be a direct call rather than a dispatch, and the edge data
cannot tell which; a second entering instruction of the reader (or of another reader) is a path
that is not the dispatch. An index whose target repeats (padding, a default handler), is entered
by more than one reader instruction, or is also entered directly, is **ambiguous**: it is never
counted as observed, never raises a contradiction, and is a review item (`ambiguous-index`). The
snapshot keeps the observed indices, the highest one and the ambiguous indices.

Reader edges alone never **contradict** a table count: a dispatch index at or beyond a claimed
count is a review item (`table-count-above`), not a contradiction.

### Topics

A routine belongs to topic T:

- **by fact** when a fact with topic T is anchored to its entity;
- **by edge** when it has a `writes` edge to a variable, or a `uses_table` edge to a table,
  whose anchored fact has topic T.

The topic of a routine comes from what it writes or uses a table of; a routine that only
**reads** a variable has no topic by that edge, but see player-facing below.

A routine is **player-facing** when it **reads or writes** a variable, or uses a table, whose
fact has a topic in `player_facing_topics`, or is itself anchored to a fact with such a topic.
That includes a routine that only reads the state (a weapon routine that reads a per-shot target
slot but never writes it). The evidence run format records no variable reads, so only the
static `reads`, `writes` and `uses_table` edges count.

It also covers **callees**: a routine called (`calls` edge), directly or through one more
call (depth 2, `PF_CALLEE_DEPTH`), by a player-facing routine is player-facing when it touches
state of a **player-facing** topic, read, write or table (state of a topic that is not
player-facing, or of an exempted variable, does not count). The spread stops at two hops from a routine
that touches player-facing state itself, so a helper shared across the program does not turn
everything player-facing.

Every player-facing routine records its **basis**: one entry per reason, `write`, `read`,
`table`, `fact` or `callee`, with the topic and the variable, table or calling routine behind
it. `kb show` (`routines.*`, `blocks.*`) and the report print it as
`(player-facing by read rom:RAM_ff0010 (weapons))`, and the JSON carries
`player_facing_basis`, so a reviewer can see why a routine is listed. The `topics` list is by
fact and by write/table edge, but every topic filter (`--topic`, the topic table, the MCP
`coverage` `topic` argument and the `kb-topic:` entity filter) also matches the topics in the
basis, so a routine that is player-facing only by reads is found under `--topic X`.

### Bytes

Every byte in `[0, size)` (`size` = manifest `cartridge.size`) gets exactly one class, by
precedence:

1. `code`: block bytes (without blocks, routine ranges);
2. `data table`: bundle tables of known size (count × width), and dossier `table` facts in a
   program space with `count` × width (`stride`, or the sum of `record` field `size`s or
   `u8/u16/u32` types);
3. `asset`: facts of kind `asset` in a program space whose `data` has `start`/`end` or
   `address`/`size`;
4. `fill`: `fill.jsonl`;
5. `unclassified`: everything else.

`unreached` is 0 in this version and reported as 0. Code bytes are reached or static-only;
table, asset and fill bytes are `inferred`. A byte claimed by two classes is an **overlap**
review item naming both claimants and the range. An executed pc inside table, asset or fill
bytes (after precedence) is a **conflict**, "executed inside data". Without `cartridge.size`
the report says `ROM size unknown` and prints absolute byte counts only.

Percentages have one decimal and are computed with integer arithmetic, rounding half up, so
they never differ between machines.

### Named states

Each run state K maps to the named states its values satisfy (see Conditions).

### Input digest

The build id is the first 12 hex digits of a sha256 over: the bundle's `manifest.json`,
`blocks.jsonl`, `functions.jsonl`, `tables.jsonl` and `fill.jsonl` bytes; each resolved run's
id and file hashes, sorted by id (unresolved runs by id and reason); the canonical JSON of the
current non-retracted facts, sorted by id; the static edges; the address mask; and the config
file bytes.

### Storage

`kb_runs` (corpus, run id, path: relative to the corpus config's `evidence_root` when the folder
is under it, absolute otherwise) and `kb_snapshots` (corpus, sequence, input digest,
JSON body; the latest two per corpus are kept). A build whose result equals the latest stored
snapshot stores nothing.

### Cost and input checks

Every listed run file is verified against `run.json` on every build. A file is hashed (sha256)
unless the parse cache holds a record of it with the same size and modification time, in which
case the recorded hash stands and the file is not read. **`calli kb build --verify`** ignores
that shortcut and re-hashes every listed file of every run: use it for final and acceptance
builds, where nothing may rest on a file's size and mtime. When the cache cannot serve a run
(its body does not decode, or its key no longer matches) and a file has to be parsed after being
verified by stat, the bytes about to be parsed are hashed and compared with `run.json` first, so
what is parsed is always what was verified. The four data files are read whole,
hashed, and parsed from those same bytes; other listed files are hashed by streaming.

The cache (`kb_run_cache`, migration 022) holds one row per registered run: the key of its
data files' hashes, a (size, mtime, hash) record per listed file, and the run's parsed data
in a compact fixed-width binary form (`kb/run_codec.rs`). A rebuild with unchanged runs
therefore reads no run data and parses nothing; adding one run parses only that run, even in a
new process. `kb build` prints `parsed N runs`.

*Why binary and not JSON, and why the whole run.* Measured on a synthetic run of 114 MB (1M
coverage rows, 1M edges, release build): hashing the files 0.93 s, parsing the JSON lines
1.07 s, deserializing the same data from a JSON cache body 0.71 s. Re-hashing plus JSON
deserializing (1.6 s) was not clearly cheaper than parsing (2.0 s) and stored 104 MB. The
binary body is about 60 MB and decodes at memory speed, and the size/mtime record removes the
hashing. The join and the checks read individual coverage rows and edges (hidden code is per
pc, checks name arbitrary pcs), so per-block aggregates would not serve them; the whole parsed
run is kept instead.

*Why trusting size and mtime is safe.* A file is trusted only when its size and mtime equal
the recorded ones, the recorded hash equals the one `run.json` lists, and its mtime was at
least 2 seconds older than the moment it was hashed (git's "racily clean" rule), so a later
write in the same clock tick cannot hide. A run whose files were rewritten with the same size,
the same mtime and different bytes, by a tool that restores mtimes, would be missed: the
same limit as `make` or `git status`. `calli kb runs remove` drops the run's cache row, so
removing and re-adding a run forces a full read and hash of its files.

A run whose encoded data is over 256 MiB is not cached: `kb build` prints
`warning: run <id> not cached: ...` and the run is read and parsed in full on every build.
Cache rows are pruned after each build to the registered runs only, so a run that is registered
but temporarily unresolved (its folder is away) keeps its row. A block or
fill run that ends before it starts, or a table whose `width * count` overflows, fails the build
with a message; a fill byte over 255 fails bundle loading.

Migrations are forward-only: `020`, `021`, `022` (the run cache) and `023` (the stored estimates)
apply in order on a fresh store and on a schema-19 store, and there is no down step.

### Run paths and the evidence root

`kb_runs` stores a run folder relative to the corpus's `evidence_root` when the folder is under
it (absolute otherwise). Set the root with `calli corpus set <corpus> evidence_root <dir>`
before registering runs. Snapshots, `kb show runs` and the `coverage` tool show the path as
registered, so moving the evidence root (and updating `evidence_root`) changes no snapshot.

A snapshot built before `variables` were stored (job 1's first builds) needs a `kb build` before
an inline condition works in `code_by_state`.

## The report

`calli kb report <corpus> [--json] [--topic T]`:

```
prog knowledge base, build 3f2a9c41d0e7
routines 288 known (241 reached, 31 static-only, 16 unreached; 11 without C); blocks 5210 (4012 reached, 1198 static-only); hidden 3; claims 412: verified 268, inferred 131, contradicted 4, open 9
ROM 524,288 bytes: code 4.1%, data tables 18.0%, assets 61.2%, fill 9.4%, unreached 0.0%, unclassified 7.3%
runs 52 (49 resolved, 3 unresolved, 1 truncated, 6 poked)
LLM artifacts 830 (all inferred)

topic         routines  reached  static-only  blocks  reached  static-only  verified  inferred  contradicted  open  player-facing
weapons             12       11            1     310      260           50        40        12             1     2  yes

contradicted claims: 1
  survey.bomb-routine [weapons] (contradicted)  Routine 0x002158 runs only with button b held
    contradicted by run w-items-run, frames 1200-1300 (coverage.jsonl 3f2a9c41d0e7): executed at 0x002158 in state {input:0}, frames 1200-1300

external mechanics: 2 (1 open)
  ext.lock-on [weapons] (open)  The third weapon locks onto a surviving target (source: instruction manual)
  ext.bomb-count [weapons]  Three bombs per life (source: wiki); 2 supporting runs, states play

player-facing static-only blocks: 37 in 9 routines (needs a reason 30, reason given 7)
needs a reason: 30 blocks in 8 routines
  0x002534 weapon [weapons by fact]: 0x002560-0x00257f (a run was truncated: long-run)
reason given: 7 blocks in 2 routines
  0x002534 weapon [weapons by fact]: 0x0025a0-0x0025b3 (waiver: owner accepts: debug path)

review items: 9 (confirmed without a resolving observation 3, table counts below the claim 1, ...; executed inside data 1, overlaps 2, entered mid-block 1, hidden inside routines 0)
  table-count-below table.enemies: highest observed index 59 of claimed count 92; not a contradiction

hidden code: 3 regions
  0x00a120 (14 instructions) outside every routine; first run w-items-run frame 1204; entered from 0x0021a8
conflicts and review items: 4  (executed inside data 1, overlaps 2, entered mid-block 1, hidden inside routines 0)
unresolved runs: old-run: cartridge differs
change since last build: routines reached +2, blocks reached +31, hidden -1, unclassified -0.4%
evidence 1.2 GB of 5 GB per cartridge; runs over 100 MB: none
```

- Adjacent static-only blocks are shown as one range. Long sections show 20 lines and point to
  `kb show`.
- Sections after the topic table, in order: **contradicted claims** (each with its
  contradicting observations), **external mechanics** (every `external` claim with its status,
  open ones first), **player-facing static-only blocks** split into "needs a reason" and
  "reason given (basis)", **review items** (claims and reasons, then job 1's counts), then job 1's
  hidden code and other items.
- A static-only block in the player-facing list carries `(a run was truncated: r)` only when a
  resolved run `r` was truncated before its end (`truncated.frame` below `frames`, or no frame
  recorded): such a run could have reached the block. The JSON carries `truncated_runs`.
- `--topic T` restricts the routine and block counts, the claims, the topic table, the
  sections and the review items to topic T (a claim is in T when its topic is T or it is
  anchored to a routine of topic T).
- "change since last build" compares with the previous stored snapshot (`none (first build)`
  for the first).
- The evidence line sums the listed file sizes of resolved runs.
- `--json` gives the same content; every count with an expansion is
  `{"count": N, "expand": "<key>"}`.

The same build always gives the same bytes.

## Commands

```
calli kb runs add <corpus> <dir>...     register run folders (absolute path + id from run.json);
                                        the same id with a different path is refused
calli kb runs list <corpus>
calli kb runs remove <corpus> <id>
calli kb build <corpus> --config FILE [--verify]   compute and store the snapshot; prints the headline,
                                        `changed: routines N, blocks N, hidden N, claims N` and
                                        `parsed N runs`
calli kb fact <corpus> <fact id | address> [--require STATUS] [--json]
                                        one fact or claim with its status and evidence
calli kb report <corpus> [--json] [--topic T]
calli kb show <corpus> <key> [--topic T] [--player-facing] [--json] [--limit N]
calli kb seeds <corpus> --out FILE
```

The diff line counts items whose status changed since the previous snapshot: routines and
blocks whose reached / static-only status differs (or that appeared or disappeared), hidden
regions that appeared or disappeared (counted as in the headline: regions inside a routine's
range are review items, not hidden code), and claims whose status changed (or that appeared or
disappeared). The first build prints `changed: first build`.

`kb show` keys:

| Key | Items |
|---|---|
| `routines.reached`, `routines.static-only`, `routines.unreached`, `routines.without-c` | routines (`--topic`, `--player-facing` filter); `unreached` = static-only with a reason |
| `blocks.static-only` | static-only blocks with their routine and reason (`--topic`, `--player-facing`) |
| `blocks.needs-reason` | static-only blocks of player-facing routines without a `shown` or `waiver` reason (`--basis write,table,read,callee,fact` keeps routines player-facing by one of those bases) |
| `claims`, `claims.verified`, `claims.inferred`, `claims.contradicted`, `claims.open` | claims with status, check and evidence, contradicted first; `claims` also lists the routine statuses in scope |
| `claims.changed` | claims whose status changed since the previous build |
| `claims.external` | `external` claims |
| `claims.perturbed` | claims with perturbed observations |
| `review` | claim and reason review items |
| `hidden`, `outside-image`, `mid-block` | hidden regions, pcs outside the image, mid-block entries |
| `overlaps`, `executed-in-data` | byte-class review items |
| `bytes.<class>` | ranges of `code`, `data-table`, `asset`, `fill`, `unreached`, `unclassified`, largest first |
| `runs`, `runs.unresolved`, `runs.poked` | registered runs |

`kb seeds --out FILE` writes the hidden-code regions as a seeds file for the decompiler, and
writes nothing (saying so) when there is no hidden code and no earlier file:

```json
{"format":1,"kind":"code-seeds","round":1,"seeds":[{"address":"0x00a120","reason":"executed in run w-items-run frame 1204, entered from 0x0021a8","first_round":1}]}
```

The file is **cumulative**. When `FILE` already holds the seeds of earlier rounds, `kb seeds`
keeps every one of them, adds the regions that are hidden now (each new seed gets the current
`round` as its `first_round`) and writes the union. A seed stays after the decompiler has made
it a routine and the region is no longer hidden; without that, the next round would seed only
the new regions, the old ones would turn hidden again and the loop would never settle.

A seed the decompiler could not make a routine is marked `"failed": true` in the file, and
`kb seeds` moves it to a separate `failed` list ("could not be made a routine"). It is never
proposed again, even if a region still points there. `kb seeds --out FILE --failed-from
MANIFEST` does the marking for you: it reads the failed targets of the decompile manifest (the
addresses in its `failed` or `failed_targets` list, as strings or objects with an `address` or
`target`) and marks those seeds. When no seed is left active, no seeds file is written (the
decompiler refuses an empty one) and the command says so.

The loop: build, `kb seeds --out seeds.json`, `decompile --seeds seeds.json`, re-index, rebuild
with the same runs, and repeat. **Stop** when a round adds no new seed, or only failed ones;
`kb seeds` says `no new seeds: the loop has converged, stop`.

## Read-only commands, `migrate`, `about`

Commands that only read the store (`corpus list`, `corpus status`, `kb report`, `kb show`,
`kb fact`, `kb seeds`, `kb runs list`, `facts list`, `facts show`, `stale`, `inspect`, `export`,
`status`, `about`) open it read-only and never upgrade it. When the store's schema is older
than the binary's they refuse:

```
store is at schema 22; run `calli migrate` (or any write command) to upgrade
```

`calli mcp`, `calli serve`, `collection list|status` and `history prune --dry-run` also open
read-only. A read-only open leaves no `-wal` or `-shm` side file: a store with no pending WAL
opens `immutable`.

`calli migrate` upgrades the store (it prints the schema before and after). The staleness the
query tools compute is cached per corpus by the snapshot, the corrections (fact edits), and
the modification times of the run folders, `run.json` files, config and claims files.

`calli about <corpus> <address> [--json]` names the routine and block holding an address. An
address inside a routine resolves to that routine and the block holding it (a claim's `about`
entry takes the same address form), and a routine without a block of its own, such as a
one-byte function, has one block: the routine itself.

## Observations in grounding

`--grounding observed` (see [facts.md](facts.md) for the other modes) is `full` plus
what the recorded evidence runs showed about the routine, so the summarize, purpose and
contract passes name the observed states, the reached and unreached paths and the callers
instead of guessing. It is the default when the corpus has a snapshot with at least one
resolved run. `none`, `facts` and `full` produce the same prompts and hashes as before.
Asking for `observed` without such a snapshot is an error. Artifacts stay `inferred`.

### The lines

After the fact lines, a function entity that the snapshot knows gets a sub-header and at
most 6 lines, in this order, each only when it applies:

```
Observed in recorded runs (absence is not proof):
- observed running in states: play, respawn-pre-roll
- blocks: 7 of 9 reached; never reached: 0x002560-0x00257f, 0x0025a0-0x0025b3
- entered from routines: FUN_000004c2 (0x0004c2), FUN_00002158 (0x002158)
- dispatched through table 0x002188 (indices observed: 0-3)
- topics: pickups (by edge), weapons (by fact)
```

| Line | Rule |
|---|---|
| `observed running in states: a, b` | named states of the routine, sorted; `observed running in no named state` when it ran only outside them; omitted when the config names no states |
| `never observed running in any recorded run` | a static-only routine; it replaces the three lines after it |
| `blocks: R of N reached; never reached: ranges` | block-level coverage; adjacent static-only blocks are one range; at most 4 ranges, then ` and N more`; omitted without a block list |
| `entered from routines: ...` | the routines holding the `from` of the entering edges (every distinct calling routine in the snapshot), sorted by address, at most 4, then ` and N more`; instruction addresses are not shown; interrupt edges are not calls and are left out |
| `entered by interrupt` | replaces the line above for a routine whose only entering edges are interrupts |
| `dispatched through table T (indices observed: 0-3)` | for each code table (at most 3, then ` and N more`) in which the routine is the target at observed indices; only the indices where the routine is the target |
| `topics: t (by fact), u (by edge)` | the routine's topics, sorted by topic name |

The section has its own budget of 800 characters (sub-header included); a line that
would overflow it, and those after it, are dropped. In `observed` mode a block can
therefore reach 2,500 + 800 characters. With no fact lines the block is the
observation section alone.

When the block carries observations, the prompt adds one sentence: "Lines under 'Observed
in recorded runs' come from executing the program; prefer them over guesses about when
the routine runs, and do not claim behaviour for blocks listed as never reached."

### Stability

The grounding hash covers the whole block, so [propagation](facts.md#propagation) re-derives
an entity only when its lines change. The lines therefore carry only the *qualitative*
picture: never frame numbers, run ids, run counts or frame counts. Adding a run that
executes only blocks already reached, in states already seen, from callers already seen,
changes no hash: `calli stale` lists nothing and an index run makes no LLM call. A run that
reaches one new block of a routine changes that routine's hash only. (The entered-from line is built from the routine's full set of
distinct calling routines, which the snapshot records sorted by address with no frame ordering;
it is capped only when rendered, so a new run's edges change it only by adding a calling routine.
A new run that lands an interrupt in another routine adds no calling routine and changes no hash.)

`calli kb build` ends with `N entities have changed grounding (observed); run calli stale
<corpus> to list them` (purpose pass only; `0 entities have changed grounding (observed)`
when none), and still makes no LLM call.

### Entity filter clauses

`--entities` (for `calli index`, `calli stale`, `calli inspect artifacts`) accepts, from the
latest snapshot:

- `kb-topic:<topic>`: routines of that topic, by fact, by edge or by reads (player-facing basis);
- `kb-player-facing`: routines in the player-facing topics.

`--entities kb-topic:weapons --entities kb-topic:pickups` selects both. Either clause fails
with a message when the corpus has no snapshot.

### Calibrated estimate

`calli index ... --estimate` renders every prompt exactly as the run would, in the selected
grounding mode, and counts input tokens with one rule (characters / 3.5, rounded up, plus the
provider's per-call overhead). Each real LLM pass records, in the run log, its calls, actual
input and output tokens, the input tokens the rule predicted, and its entity-selection digest.

Calibration pools on the base model's name. With tier routing on, calls made on other tiers
are pooled with it, so the figures are approximate.

For a pass and model, once the run log holds at least 20 completed calls (with recorded
tokens), the estimate uses their mean output tokens per call and their actual/predicted input
ratio, and the table says `calibrated from N calls`. With fewer it uses the defaults (half of
`max_tokens` as output) and says `uncalibrated`. Cost uses the price table in
`callimachus-llm`'s `pricing.rs`; subscription providers get the API-equivalent figure,
labelled so.

The estimate is stored per (corpus, pass, selection digest). `calli inspect runs <corpus>`
shows each run's actual calls, tokens and cost next to the estimate made for the same pass and
selection in the 24 hours before it.

The selection digest covers `--entities` (order and duplicates ignored) and `--grounding` only.
An omitted `--grounding` is keyed as `default`, so it does not match an explicit value that
happens to equal the corpus default. `--full` and the caps are not part of the digest.

## MCP tools

See [mcp-tools.md](mcp-tools.md): `coverage` (the report JSON or one expansion),
`code_by_state` (routines observed in a named state or an inline condition, optionally only
those touching an entity, and claims "claimed to run here, not observed"), `fact` and
`list_facts` with `require_status` (the generator contract), the statuses, `coverage` and
`routine_status` on entities from `entity`, `observed` on `entity_edges`, `kb` on
`explain_component`, and the `routines` / `routines_without_c` / `platform` fields of
`corpus_overview`.

## Claims and statuses

Every statement about the program carries exactly one **status**, with the evidence behind it:

| Status | Meaning |
|---|---|
| **verified** | At least one observation from a resolved, unperturbed run supports it, and no such observation contradicts it. |
| **inferred** | Supported only by static reading, deduction or an LLM. Nothing contradicts it. |
| **contradicted** | At least one observation contradicts it. It is shown with that observation. |
| **open** | Something exists, but its meaning is not claimed (a fact with confidence `unknown`, or an unanchored question). |

Rules:

- **An LLM never verifies anything.** Summaries, purposes and contracts are not claims. They are
  counted separately ("LLM artifacts N (all inferred)") and every surface tags them `(inferred)`.
- **Absence of an observation is never a contradiction**, only a review item.
- **No winner is picked silently.** A contradiction is shown next to the observation that
  contradicts it, in entity output, in the report and in queries.
- **A dossier `confirmed` fact is verified only through an observation that resolves here.**
  Otherwise it stays `inferred` and is listed for review as "confirmed in the facts, no
  resolving observation".

### What is a claim

- every current (non-retracted) fact;
- every claim of the claims files named by the config.

### Config additions (format stays 1)

```json
{"format": 1, "player_facing_topics": ["..."], "states": ["..."],
 "claims": ["survey.json", "mechanics.json", "checks.json"],
 "reasons": "reasons.json"}
```

Both are paths relative to the config file. A file that cannot be read stops the build.

### Claims file (format 1)

```json
{"format": 1,
 "claims": [
   {"id": "survey.bomb-routine", "origin": "survey", "topic": "weapons",
    "text": "Routine 0x002158 runs only with button b held",
    "about": ["0x002158"],
    "check": {"executes_only_when": {"at": ["0x002158"], "when": {"var": "input", "held": "b"}}}},
   {"id": "ext.lock-on", "origin": "external", "source": "instruction manual", "topic": "weapons",
    "text": "The third weapon locks onto a surviving target"}
 ],
 "checks": [
   {"fact": "bomb.reset", "check": {"value_after": {"var": "var.bombs", "transition": {"var": "var.dead", "from": 1, "to": 0}, "equals": 3}},
    "depends_on": ["var.dead"]}
 ]}
```

| Field | Rule |
|---|---|
| `id` | the fact-id pattern ([facts.md](facts.md)); must not equal a fact id; unique across claims files |
| `origin` | `survey`, `external`, `owner` or `other` |
| `source` | required for `external` (the manual, a wiki, a review) |
| `topic` | free text, normally a fact topic |
| `text` | 1 to 300 characters |
| `about` | addresses, fact ids or entity names; each must resolve, otherwise a warning, and the claim is shown unanchored (review item `unanchored`) |
| `check`, `depends_on` | optional; `depends_on` lists variable facts the claim depends on |

`checks[]` attaches a check (and `depends_on`) to an **existing fact**, which must exist and not
be retracted; a fact takes at most one attached check.

An invalid record stops the build with an error naming the file, the id, the JSON path and the
reason: `survey.json: survey.bomb-routine: $.claims[0].check.executes_only_when.when.var: `var.x` is not a variable fact`.

An `about` address resolves to the routine of the code map at that address, else to entities
with that canonical address; a fact id resolves to its anchors (or its materialised entity); an
entity name resolves by canonical name or alias, or as an entity id.

### Checks

Each check reads some variables (below); `depends_on` adds more. **List `depends_on` for every variable a poke could disturb**:
perturbation goes by the declared variables (the check's own plus `depends_on`) and by pokes
that overlap them, so a variable the claim relies on but does not declare cannot make a poked
run's observation perturbed. Checks are evaluated per
resolved run. A run that does not watch a variable the check needs is **not evaluable** for it
(the claim lists the run and why).

| Check | Reads | Supported when | Contradicted when |
|---|---|---|---|
| `executes {at: [addr...], when?: COND}` | `when`'s variables | an `at` pc executed in a run state satisfying `when` (or in any state) | never |
| `executes_only_when {at, when}` | `when`'s variables | an `at` pc executed, and every such execution was in a state where `when` holds | an `at` pc executed in a run state where `when` is false (evaluable in that run) |
| `value_unchanged_across {var, transition: {var, from, to}}` | `var`, the transition var | `var` is equal in the segment before and the segment at an observed transition | `var` differs between those two segments |
| `value_after {var, transition, equals: N}` | `var`, the transition var | `var` equals N in the segment at an observed transition | `var` differs from N there |
| `values_within {var, in?: [..], min?, max?}` | `var` | `var` was observed and every observed value is inside | any observed value is outside |
| `table_count {table: fact id or address, count}` | nothing | the highest observed dispatch index h is `count − 1` | nothing (h ≥ `count` is the review item `table-count-above`) |

- `executes` and `executes_only_when` read the run's `coverage.jsonl` rows and evaluate `when`
  per run **state** (the variables must be watched with `state: true`). A state in which a
  variable has no value is neither for nor against.
- The value checks read `timeline.jsonl` (every watched value, `state` or not). A **transition**
  is a boundary between two consecutive segments where the transition variable goes from
  `from` to `to`; the first segment has no boundary before it, so no transition is observed
  there. A variable changing in the same segment as the transition (both change at the same
  frame) differs at the boundary: a contradiction for `value_unchanged_across`.
- `table_count` uses job 1's dispatch observations: index i is observed when an edge from a
  reader routine of the table goes to `targets[i]`. h < `count − 1` is a **review item**
  ("highest observed index h of claimed count N; not a contradiction") and the status stays at
  its base. h ≥ `count` is a review item too (`table-count-above`), never a contradiction: an
  edge from a reader to a table target can be a direct call rather than a dispatch, and the edge
  data cannot tell which. The table must be a code table of the bundle with decoded `targets`; otherwise the
  check is not evaluable. `table_count` is applied **automatically** to every `table` fact with
  a `count` and a `code` object, unless a check is attached to the fact explicitly.
- `COND` is the condition grammar above plus one leaf, `{"state": "<named state>"}`, which holds
  when the run state satisfies that named state's `when`. A named state's own condition cannot
  use this leaf.

### Perturbation

A run is **perturbed** for a claim when any of its `pokes[].variables` is among the check's
variables ∪ `depends_on`, or when a poke's address range (`address`, `size`, masked with the
corpus `address_mask`) overlaps such a variable fact's `address`/`size`. Its observations are
recorded and shown, marked perturbed, but **not counted**. A poked run may support or
contradict claims that do not depend on the poked variables.

### Base status (no observation)

| Claim | Base |
|---|---|
| fact `unknown` | open |
| fact `inferred` | inferred |
| fact `confirmed` | inferred, plus a review item unless the final status is verified or contradicted |
| claim of origin `survey`, `owner`, `other` | inferred |
| claim of origin `external` | open without a check, inferred with one (anchoring a mechanic to code is static reading) |

### Final status (K4.1)

In this order:

1. any counted contradicting observation → **contradicted**;
2. else any counted supporting observation → **verified**;
3. else the base status.

### Evidence records

Each counted or perturbed observation becomes one record per run and effect: the run id, the
frames (first..last of the matching coverage rows, timeline segments or dispatch edge), the
artifact file name (`coverage.jsonl`, `timeline.jsonl`, `edges.jsonl`) and its sha256 from
`run.json`, the named states involved, and a one-line detail (for example `executed at 0x002158
in state {input:0}, frames 1200-1300`). A verified claim also shows the number of supporting runs
and the named states they covered. If a run's file is deleted or changed, the run becomes
unresolved and its records disappear on the next build; the claim returns to its base status
and the diff line counts it.

### Routine status

For every routine: the status of its role claim, which is an anchored `routine` fact; else a
claims-file claim whose `about` names it; else `inferred` when it has an LLM purpose; else
`open`.

### Reasons file (format 1)

```json
{"format": 1, "reasons": [
  {"target": "0x002560", "kind": "block", "basis": "waiver", "reason": "owner accepts: debug path", "by": "owner"},
  {"target": "0x00a000", "kind": "routine", "basis": "inferred", "reason": "only called from the debug entry; no input path found"},
  {"target": "0x002580", "kind": "block", "basis": "shown", "reason": "guarded by a flag never set", "evidence": "free text or a path"}]}
```

- `kind` is `block` (the block starting at `target`) or `routine` (the routine at `target`;
  the reason covers all its blocks that have no block reason). `basis` is `shown`, `waiver` or
  `inferred`.
- A static-only routine moves from "static-only" to **"unreached (with reason)"** in the
  headline when it has a **routine-level** reason that is enough, or when **every one of its
  blocks** has a reason that is enough. A reason for some of its blocks does not move it: the
  other blocks still need one. In a **player-facing** routine only a `shown` or `waiver` reason
  is enough; a routine with only `inferred` reasons stays in "static-only, needs a reason".
  Elsewhere any basis is enough.
- A `waiver` must carry `by` (its owner) and a `shown` reason must carry `evidence`. A reasons
  file with either missing is refused, naming the file, the target and the field, e.g.
  `reasons.json: 0x002560: $.reasons[0].by: a waiver must name its owner in `by``.
- Static-only blocks in a **player-facing** routine need basis `shown` or `waiver`. Without one
  they are listed as **needs a reason**; `inferred` is not enough there. Outside player-facing
  routines any basis is enough.
- A reason whose target is reached is a review item ("reason given for code that runs"); a
  target not in the code map is a review item too.

### External mechanics (K18)

Statements from outside sources (a manual, wikis, reviews) are claims with origin `external`.
Each must end verified, contradicted, or visibly open in the report's "external mechanics"
section. Anchoring one to code (a check such as `executes` at the block that would implement
it) makes it inferred; a run that executes that code verifies it.

### Review items

| Kind | When |
|---|---|
| `confirmed-no-observation` | a `confirmed` fact that is neither verified nor contradicted |
| `table-count-below` | `table_count` with h < count − 1 in every counted run |
| `table-count-last-index` | `table_count` whose only dispatch evidence is a reader's edge to the last index (`count − 1`); a direct call looks the same, so it does not verify the count |
| `table-count-above` | `table_count` with a reader edge to an index at or beyond the count (not a contradiction: reader edges can be direct calls) |
| `not-evaluable` | a check no resolved run can evaluate |
| `no-observation` | a check some run can evaluate, with no observation at all |
| `perturbed-only` | a claim observed only in perturbed runs |
| `unanchored` | a claim whose `about` does not resolve |
| `reason-for-running-code` | a reason whose target is reached |
| `reason-target-unknown` | a reason whose target is not in the code map |
| `ambiguous-index` | a table index dispatched to whose target repeats in the table, is entered from more than one reader instruction, or is also entered directly |

Job 1's items (executed inside data, overlaps, entered mid-block, hidden inside routines) follow.

### Generator contract

A generator (a tool that writes code or docs from the knowledge base) asks for facts with the
status it requires:

```
calli kb fact <corpus> <fact id | address> [--require verified] [--json]
```

prints the fact (or claim) with its status, base status, check and evidence. With `--require`
and a different status it prints `refused: <id> is <status>` and exits **3**. The MCP `fact`
tool and `list_facts` accept `require_status` and return
`{"refused": {"fact": ..., "status": ...}}` instead of the value.

**A stale status never passes.** Each fact claim stores a hash of its fact record in the
snapshot, and the snapshot records what it was built from: the registered run ids, a digest of
the config file, and a digest of every claims file and the reasons file the config names (the
survey, external-mechanics and check claims). `kb fact`, `fact` and `list_facts` compare these
with the facts, registered runs and files as they are now, and check that the run folders
behind a `verified` or `contradicted` status are still registered and resolve (`run.json` and
the evidence file exist). A fact edited or retracted after the build, a fact added after it, or
a missing run folder makes that status **`stale`**. A run **registered after the build**, a run
**removed**, or an **edited (or missing) config, claims or reasons file** makes **every** status
of the build stale. A build made before inputs were recorded is stale too. The config file is
found through the path `kb build` recorded in the corpus config (`kb_config_path`, the
absolute path as it was given, not resolved through symlinks, because the claims files are read
relative to it as given; `kb_config_real_path` records the canonical path as well, so a
symlinked config does not read as stale); a build
given the config as bytes rather than a file cannot be re-read, so its config and claims files
are not compared. A stale status is refused
under `--require` / `require_status` whatever the status asked for, and printed as
`<id> is stale: <why>; stale build: rebuild`. JSON and MCP return `"status": "stale"` (with
`reason` in a refusal; the recorded status stays in `build_status` and the reason in `stale`
when the value is returned). Run `calli kb build` to clear it. `entity`, `explain_component`
and `entity_edges` apply the same check to the statuses they show: a stale one is shown as
`stale`, with the reason in `stale`.

A `verified` status always rests on an observation with a non-empty artifact hash and frames;
a supporting record without them does not verify.

### Query surfaces

- `entity`: facts and claims anchored to the entity show their status (text: `(inferred)`,
  `(contradicted)`, `(open)`, and `(perturbed: N runs)`; verified is unmarked) with their
  evidence records, contradicted first. Summary, purpose and contract are tagged `(inferred)`.
  A function adds its routine status and reasons.
- `entity_edges` on a variable or table entity adds `observed`: each static reader and writer
  with its routine's observed named states (runs, frames, first `(run, frame)`) or `never
  observed running`; for a watched variable, its **value changes** per run (the number of
  changes and the first 20 `(frame, old -> new, named states)`, extracted at build time); and
  the claims about the entity with statuses.
- `explain_component` keeps its fields and adds `kb` for the component's routines (or, with
  `topic`, the routines of that topic): role and status, the variables they read and write
  with observed writers and states, claims with statuses and evidence (contradicted first),
  and a line saying sound requests and timing are not captured in this phase.
- `code_by_state` adds `claimed_not_observed`: claims whose check is `executes` with a `when`
  that is exactly `{"state": NAME}` (or the named state's condition as written) and that are not
  verified.
