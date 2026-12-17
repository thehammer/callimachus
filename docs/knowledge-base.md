# Knowledge base: evidence runs and coverage

For a decompiled program (a [binary-export](binary-export.md) corpus), the knowledge base says
**what we know, how we know it, and what we have not checked**. This page covers the first
part: **evidence runs** and the **coverage join**. An evidence run records what the program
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
  blocks), up to 8, earliest first.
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
the table's `readers`. The snapshot keeps the observed indices and the highest one.

### Topics

A routine belongs to topic T:

- **by fact** when a fact with topic T is anchored to its entity;
- **by edge** when it has a `writes` edge to a variable, or a `uses_table` edge to a table,
  whose anchored fact has topic T.

It is **player-facing** when any of its topics is in `player_facing_topics`. The basis
(`fact` wins over `edge`) is kept for display.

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

Run files are hashed by streaming and only the four known data files are parsed. A parsed run is
cached by its file hashes, so a rebuild with unchanged runs does not parse them again. A block or
fill run that ends before it starts, or a table whose `width * count` overflows, fails the build
with a message; a fill byte over 255 fails bundle loading.

Migrations are forward-only: `020` and `021` (and `022`, the stored estimates) apply in order on a fresh store and on a schema-19
store, and there is no down step.

## The report

`calli kb report <corpus> [--json] [--topic T]`:

```
prog knowledge base, build 3f2a9c41d0e7
routines 288 known (241 reached, 47 static-only, 0 unreached; 11 without C); blocks 5210 (4012 reached, 1198 static-only); hidden 3
ROM 524,288 bytes: code 4.1%, data tables 18.0%, assets 61.2%, fill 9.4%, unreached 0.0%, unclassified 7.3%
runs 52 (49 resolved, 3 unresolved, 1 truncated, 6 poked)

topic         routines  reached  static-only  blocks  reached  static-only  player-facing
weapons             12       11            1     310      260           50  yes

player-facing static-only blocks: 37 in 9 routines
  0x002534 weapon [weapons by fact]: 0x002560-0x00257f, 0x0025a0-0x0025b3

hidden code: 3 regions
  0x00a120 (14 instructions) outside every routine; first run w-items-run frame 1204; entered from 0x0021a8
conflicts and review items: 4  (executed inside data 1, overlaps 2, entered mid-block 1)
unresolved runs: old-run: cartridge differs
change since last build: routines reached +2, blocks reached +31, hidden -1, unclassified -0.4%
evidence 1.2 GB of 5 GB per cartridge; runs over 100 MB: none
```

- Adjacent static-only blocks are shown as one range. Long sections show 20 lines and point to
  `kb show`.
- `--topic T` restricts the routine and block counts, the topic table and the player-facing
  section to routines of topic T.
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
calli kb build <corpus> --config FILE   compute and store the snapshot; prints the headline and
                                        `changed: routines N, blocks N, hidden N`
calli kb report <corpus> [--json] [--topic T]
calli kb show <corpus> <key> [--topic T] [--player-facing] [--json] [--limit N]
calli kb seeds <corpus> --out FILE
```

The diff line counts items whose status changed since the previous snapshot: routines and
blocks whose reached / static-only status differs (or that appeared or disappeared), and hidden
regions that appeared or disappeared. The first build prints `changed: first build`.

`kb show` keys:

| Key | Items |
|---|---|
| `routines.reached`, `routines.static-only`, `routines.without-c` | routines (`--topic`, `--player-facing` filter) |
| `blocks.static-only` | static-only blocks with their routine (`--topic`, `--player-facing`) |
| `hidden`, `outside-image`, `mid-block` | hidden regions, pcs outside the image, mid-block entries |
| `overlaps`, `executed-in-data` | byte-class review items |
| `bytes.<class>` | ranges of `code`, `data-table`, `asset`, `fill`, `unreached`, `unclassified`, largest first |
| `runs`, `runs.unresolved`, `runs.poked` | registered runs |

`kb seeds` writes the hidden-code regions as a seeds file for the decompiler, and writes
nothing (saying so) when there is no hidden code:

```json
{"format":1,"kind":"code-seeds","seeds":[{"address":"0x00a120","reason":"executed in run w-items-run frame 1204, entered from 0x0021a8"}]}
```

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
| `entered from routines: ...` | the routines holding the `from` of the entering edges (every distinct calling routine in the snapshot), sorted by address, at most 4, then ` and N more`; instruction addresses are not shown |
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
it is capped only when rendered, so a new run's edges change it only by adding a calling routine.)

`calli kb build` ends with `N entities have changed grounding (observed); run calli stale
<corpus> to list them` (purpose pass only; `0 entities have changed grounding (observed)`
when none), and still makes no LLM call.

### Entity filter clauses

`--entities` (for `calli index`, `calli stale`, `calli inspect artifacts`) accepts, from the
latest snapshot:

- `kb-topic:<topic>`: routines of that topic, by fact or by edge;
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
those touching an entity), the `coverage` object on function entities from `entity`, and the
`routines` / `routines_without_c` / `platform` fields of `corpus_overview`.
