# Facts: confirmed knowledge as scholia

Some knowledge cannot be derived from source code: "RAM `0xFF981A` is the
current stage number, `u16`, confirmed by a watch", or "reading the version
port tells you the region". Callimachus imports such **facts** from JSON files,
stores them as scholia (no LLM involved), anchors them to entities by address,
and lets a game corpus link to a shared **reference corpus** for its platform.

Facts live in the existing scholia table; no migration is involved. (Migration 020 only adds the grounding hash on artifacts; see "Propagation".)

## Fact format (format 1)

A facts file is `{"format": 1, "facts": [ ... ]}`. A fact:

```json
{"id": "var.stage", "kind": "variable", "topic": "main-loop",
 "summary": "Current stage number, 1-5",
 "data": {"space": "wram", "address": "0xFF981A", "size": 2, "type": "u16"},
 "confidence": "confirmed", "evidence": ["ev.watch-stage"], "notes": "optional"}
```

| Field | Rule |
|---|---|
| `id` | `[a-z0-9][a-z0-9._-]{0,95}` |
| `kind` | any string (see below) |
| `summary` | 1-300 characters |
| `confidence` | `confirmed`, `inferred` or `unknown` |
| `evidence` | non-empty list of strings (ids are stored, not validated) |
| `topic`, `notes` | optional strings |
| `data` | kind-specific object |

Kinds with defined `data`:

| Kind | `data` |
|---|---|
| `variable` | `space`, `address`, `size` |
| `table` | `space`, `address`, and `record` or `stride` |
| `routine` | `space`, `address`, `role` |
| `region` | `space`, `start`, `end` (`end` must not be less than `start`) |
| `format`, `rule`, `constant`, `behaviour`, `asset` | optional, free JSON object (e.g. `{"bytes": 32}`); a non-object `data` is rejected |
| `variant` | `variant` (id), `affects` (list of fact ids or addresses), optional `detects` |
| `layout` | `name`, `bases`, `fields` (see "Layouts"), optional `functions`, `registers` |
| `platform` | free object naming the variant values a game uses, e.g. `{"region": "pal-overseas", "pad": "6-button"}` |

Other kinds (`codec`, or any string)
are accepted and stored without anchoring.

An **index file** is any JSON object with a `"facts": ["a.json", "b.json"]`
list of plain file names in the same folder. All listed files are imported and
other keys are ignored, so an existing folder of fact files that has such an
index can be imported by pointing `calli facts import` at the index. Listed
names containing `/`, or equal to `.` or `..`, are refused.

An invalid record is rejected with a line naming the file, the fact id and the
reason; the other records still import.

### Confidence

A fact's `confidence` label maps to the numeric confidence stored on its
materialised entity and on `affects` edges (`confidence_score` in
`corrections/facts.rs`): `confirmed` → 1.0, `inferred` → 0.6, `unknown` → 0.3.
An `affects` edge takes the lower of the variant's and the target fact's
score. `entity` output carries the label on each `reference` and `variant`
entry, and text output marks non-confirmed ones, e.g. `(inferred)`.

### Confidence and status

A fact's `confidence` is what its source says. Its **status** is what the knowledge base can
show (see [knowledge-base.md](knowledge-base.md#claims-and-statuses)): every current fact is a
claim, and a `calli kb build` gives it exactly one status.

| Confidence | Status without an observation | With observations |
|---|---|---|
| `unknown` | open | verified or contradicted by a check |
| `inferred` | inferred | verified or contradicted by a check |
| `confirmed` | inferred, and listed for review ("confirmed in the facts, no resolving observation") | verified or contradicted by a check |

A `confirmed` label alone never verifies a fact: only an observation from a resolved,
unperturbed evidence run does. Checks are attached to facts in a claims file's `checks[]`;
`table` facts with a `count` and a `code` object get a `table_count` check automatically. Once a
corpus has a build, `entity` text shows the status instead of the confidence tag.

### Import warnings

A variant whose `data.affects` names a fact id not in the import, or an
address that matches no entity, does not fail the import. The import prints
`warning: variant <id>: ...` and counts it in the summary (`warnings N`).

## Anchoring

On every import, facts of kind `variable`, `table` and `routine` with a
`data.address` are anchored to entities of the corpus with the same address.
An entity's address is the first alias in canonical form (`0x` + lowercase hex)
such as `0xff981a`; the C adapter adds these for decompiler names
(`RAM_ff981a`, `FUN_000071d0`, `_DAT_00c00004`). For `routine` facts,
entities of kind `function` are preferred.

Two corpus config keys control this (set them with `calli corpus set`):

- `address_mask`: hex string. Both the fact address and entity addresses are
  masked before comparison, so `0xFFFF0010` matches `RAM_ff0010` with mask
  `0xffffff`.
- `cpu_spaces`: list of address spaces that anchor, e.g. `["rom","wram","io"]`.
  A fact whose `data.space` is not listed (say, a video-memory space) never
  anchors. When absent, every space anchors.

`region` facts never anchor (ranges are for grounding later); `variant` facts
anchor to nothing.

A fact id becomes a virtual alias of its anchor entities, so
`calli inspect entities` / the `entity` tool resolves `var.stage` to
`RAM_ff981a`, and `entity RAM_ff981a` lists the fact (summary, confidence,
evidence, notes).

### Materialised entities

Every fact with no anchor, and every `variant`, `region`, `constant` and
`platform` fact, gets an entity `{corpus}:fact.{fact-id}`: `canonical_name` is
the fact id, kind is `fact_{kind}`, the description is the summary, and the
alias is the canonical address when the fact has one in an anchoring space.
This gives reference corpora (which have no address entities) and never-named
RAM variables something to look up and link.

### Re-import, diff and prune

A scholion is appended only for new or changed records (the record plus its
anchors are compared). Re-importing the same file adds nothing. With
`--prune`, facts present in the corpus but absent from the import get a
`retracted` scholion and disappear from queries.

## Layouts

A `layout` fact names the fields of an object reached through a pointer plus
offset (see "Field accesses" in `c-free-identifiers.md`):

```json
{"id": "layout.obj", "kind": "layout", "topic": "other", "summary": "Active object record",
 "data": {"name": "obj", "bases": ["unaff_A2", "in_A2"],
          "functions": ["FUN_00001c04", "FUN_00001d20"],
          "fields": [{"offset": "0x10", "name": "x", "type": "s16", "summary": "x position, whole pixels", "confidence": "confirmed"},
                     {"offset": "0x12", "name": "y", "type": "s16"}]},
 "confidence": "inferred", "evidence": ["ev.dec-objects"]}
```

Validation: `name` matches `[a-z][a-z0-9_]{0,31}`; `bases` is non-empty (unless `array` is given, see "Arrays of records"); `fields`
is non-empty with unique names (same pattern) and hex `offset`s (`-0x4` is
allowed); `type` is free text (letters, digits, `_`, space, `*`, up to 32
characters, as for `variable`); a field's `confidence` defaults to the
layout's. Optional `registers` maps a base to its CPU register
(`{"unaff_A2": "a2"}`); otherwise a base ending `_<letter><digit>` gives the
register (`unaff_A2` → `a2`).

**Scoping.** Register-style bases (`in_*`, `unaff_*`, `extraout_*`, with or
without a `_NN` suffix) are named after a register at a function's entry, so
`in_A0` in one function is usually a different object from `in_A0` in another.
`data.functions` lists the functions (ids, names or `0x` addresses) a layout is
scoped to; it may also be `{"include": [..], "exclude": [..]}`.

- With `functions`, anchors are only the field entities accessed in those
  functions. A register-style base gives one function-qualified entity per
  function; any other base gives its shared entity when one of the functions
  accesses it.
- Without `functions`, a register-style base does **not** anchor. Import warns
  `layout <id>: base <b> is per-function; give data.functions` (counted in
  `warnings`). Any other base (a real global, a named struct pointer, a
  parameter) anchors globally.

**Anchoring.** Field entities of register-style bases are function-qualified:
id `{corpus}:{base lowercased}+0x{off}@{function lowercased}`, name
`{base}+0x{off}`. Other bases keep `{corpus}:{base lowercased}+0x{off}`, shared
by every function. Each anchor gets the virtual alias `{name}.{field}` (`obj.x`),
so `entity obj.x` resolves (ambiguously when it spans several functions;
`entity_edges` lists the readers and writers of each). The entity output shows a
synthetic fact `layout.obj.x` of kind `field`: summary is the field's `summary`
or `obj.x`, confidence the field's or the layout's. A field entity anchored by a
layout takes `confidence_score` of that confidence instead of the adapter's 0.5.
`calli facts show` and `calli inspect entity <corpus> <name>` print the facts anchored on each entity, tagged `(inferred)`
or `(unknown)` when not confirmed.

**Annotation.** `functions` (names or ids; `exclude` removes some; empty = all) restricts where the layout applies when annotating source. `read` with
`annotate: true` (MCP) and `calli inspect chunk <location> --annotate` rewrite
C as `unaff_A2->x /* obj+0x10 s16 */`; in binary-export chunks, disassembly
comments with an operand `$10(a2)`, `0x10(a2)` or `($10,a2)` on a field's
register get ` ; obj.x` appended. Bare displacements in disassembly are decimal;
`$` and `0x` mark hex.

### Arrays of records

A layout may describe a fixed-address array of records (a slot table) instead of
a pointer base:

```json
{"id": "layout.enemy", "kind": "layout", "topic": "other", "summary": "Enemy slot",
 "data": {"name": "enemy",
          "array": {"address": "0xFF8A00", "stride": "0x40", "count": 40},
          "fields": [{"offset": "0x1c", "name": "h", "type": "s16"}]},
 "confidence": "inferred", "evidence": []}
```

`array.address` and `array.stride` are hex strings (or integers); `count` is
optional and informational. With `array`, `bases` may be omitted (it can still
be given). The address is masked with the corpus `address_mask`, like address
aliases, so `RAM_ff8a00`, `DAT_00ff8a00`, `0xff8a00` and mirror spellings match.

The C adapter emits slot fields `slot_ff8a00+0x1c` (function-independent ids;
see "Arrays of records" in `c-free-identifiers.md`). The layout anchors those
whose masked address is the array start and whose offset is a field's offset;
an access through `ADDR_K` (array start plus `K < stride`) counts as field
`K + offset`. Each anchor gets the alias `enemy.h` and the synthetic field fact,
as for any layout. A slot field that records the stride it was walked with
(`stride:0x40` alias) must match `array.stride`; otherwise it is not anchored and
the import warns `layout <id>: array stride 0x20 differs from stride 0x40 walked
at slot_ff8a00+0x1c; not anchored` (counted in `warnings`). `data.functions`
scopes an array layout like any non-register base (only slot fields an in-scope
function touches anchor).

Annotation renders `p->h /* enemy[].h +0x1c s16 */` for walking pointers and
`enemy[i].h` / `enemy[3].h` for indexed and constant-slot forms. A walk or
index whose stride differs from the layout's is left alone.

Not supported: arrays reached through a pointer stored in RAM, records of
variable size.

## Reference corpora, linking and variants

A corpus whose config has `"role": "reference"` is a reference corpus: a
per-platform body of hardware knowledge (for example markdown pages plus a
facts file) shared by every game of that platform. Put the game corpora and the
reference corpus in one collection, then:

```
calli link addresses <collection>
```

For every non-reference corpus G and reference corpus R in the collection, and
every entity of G with an address, if R has a fact entity or an anchored fact
at the same masked address (each corpus uses its own mask), a `references`
entity link is added from G's entity to R's entity. Existing links are not
duplicated; the command prints how many were added.

`variant` facts describe behavioural differences (region bits, pad protocol,
a boot handshake, sound-chip revisions). For each item in `affects` (a fact id
or an address) an `affects` edge is created from the variant entity, with
`origin_scope = "fact"`. These edges are rebuilt on every import. The `entity`
output of a game entity shows the linked `reference` entities and the
`variants` reachable from them through one `affects` edge.

The `platform` fact of a game corpus is reported by `corpus_overview` as
`platform`.

## How facts reach the LLM

The summarize (function chunks), purpose and contract passes put a **verified
context** block in each prompt, after `Kind:` and before the code, and (in
`full` mode) show the code with struct fields named after layouts. No LLM is
involved in building either.

The block starts with this header, then one `- ` line per fact:

```
Verified context from the project's fact base (prefer it over guesses; if the code contradicts a fact, say so):
```

Lines are collected in this priority order and deduplicated:

1. facts anchored to the entity itself (a routine's role, convention);
2. for each `reads`/`writes`/`uses_table` target: its facts, its linked
   reference entity (tagged `reference`) and the variants reachable through one
   `affects` edge, e.g. `- reads _DAT_00a10001 = version port (reference, confirmed). Variant: region bits 7-6 select 50/60 Hz and language (confirmed)`;
3. field facts of field-entity targets, looked up for the entity's own function:
   `- writes unaff_A2+0x10 = obj.x: x position, whole pixels (s16, confirmed)`;
4. direct callees with a `routine` fact:
   `- calls FUN_00650c = unpack: decompress a blob into RAM (confirmed)`; a callee
   name shared by several candidates (binary-export `caseD_1`) is listed once as
   `- calls caseD_1 (ambiguous: N candidates)`, never with one candidate's fact;
5. the `region` of any other address-named target: `- reads DAT_00012000: in ROM region "rom" (confirmed)`;
6. `constant` facts (`data.value`) whose value occurs as a literal in the code
   (hex compared case-insensitively and numerically: `0x2C0` matches `0x2c0`).

Each line ends with the fact's own confidence word (`confirmed`, `inferred`);
`unknown` facts read `(meaning open)`. The block is capped at 40 lines and 2,500
characters in priority order; the rest becomes `- … N more omitted`. An entity
with no lines gets no block, and its prompt is unchanged. When a block is
present the prompt adds: "Use the names from the verified context (e.g. obj.x,
the port names) in your answer."

### Modes

`calli index <corpus> --grounding none|facts|full|observed`:

| Mode | Prompt gets |
|---|---|
| `none` | exactly what it got before facts existed |
| `facts` | the verified-context block |
| `full` | the block and source with fields named (`unaff_A2->x /* obj+0x10 s16 */`) |
| `observed` | `full`, plus lines on what recorded evidence runs showed: see "Observations in grounding" in [knowledge-base.md](knowledge-base.md) |

Without the flag, the mode is `observed` when the corpus has a knowledge-base
snapshot with at least one resolved run, else `full` when the corpus has any
fact or reference link, otherwise `none`. `--grounding observed` on a corpus
without such a snapshot is an error. Each pass logs `[purpose] grounding=full
entities_with_context=N avg_lines=M`, and `--estimate` includes the block in its
prompt lengths.

The Layer-2 cache key includes a hash of the block, the annotated source and the
mode; entities with no grounding keep their old keys. Each artifact also
records that hash, so a changed fact re-derives exactly the entities it
touches: see "Propagation".

### Inspecting

```
calli inspect grounding <corpus> <entity> [--mode none|facts|full|observed]
```

prints the block and the annotated source for one entity, with no LLM call.

## Propagation

Every summary (function chunks), purpose and contract records the hash of the
grounding it was made with (`grounding_hash`, migration 020; `""` for an entity
with no grounding). A pass skips an entity only when an artifact for the model
exists **and** its hash equals the entity's current grounding hash. After a
fact import, the next run therefore re-derives exactly the entities whose
grounding changed, and skips the rest. Re-derivations caused by a changed hash
are counted as `restaled` in the pass stats and logged
(`[purpose] re-derived N entities whose grounding changed`).

What changes an entity's grounding follows "How facts reach the LLM":

- a fact about a variable or table re-derives the entities that read, write or
  use it;
- a fact about a routine re-derives that routine and its direct callers;
- a layout change re-derives every function that touches a changed field;
- a changed or new reference link, variant or region fact re-derives the
  entities whose block mentions it;
- a retracted fact re-derives what it used to ground.

**No cascade.** The grounding holds facts only, never LLM-generated text, so
re-deriving a routine does not make its callers stale: only a fact does. The
summaries of files and the corpus summary, which are built from the summaries
below them, are also not re-derived (they carry no grounding).

**Upgrading.** Artifacts made before migration 020 have no recorded hash
(`NULL`). They count as having an empty grounding: a corpus without facts is
not re-derived after upgrading, while an entity that now has grounding is
stale, since its artifact was made without it. Applying the migration needs no
LLM run. Migration 020 is forward-only: an older binary refuses a database
that has it.

**Determinism.** The grounding hash does not depend on the order the database
returns rows in: edges are read in a fixed order, and the lines of each
priority bucket are sorted before deduplication and rendering. Reinserting
edges in another order leaves the hash, and so the artifacts, untouched. A
failed read fails the build rather than producing a different hash.

**Code edits.** Nothing upstream re-derives a purpose or contract when only a
function's body changes (they are skipped by grounding hash alone). So for an
entity with a non-empty grounding, the hash also covers a digest of the
entity's own source chunk: an edit re-derives that entity and only it.
An entity with no grounding keeps its empty hash and its existing artifacts.

`--full` still re-derives everything. `--grounding none` run over artifacts made
with grounding re-derives them too (their grounding is now empty); pass the
mode the artifacts were made with, or none, to keep them.

### Listing what is stale

```
calli stale <corpus> [--pass summarize,purpose,contract] [--entities <spec>...] [--json]
calli stale <corpus> --why <entity>
```

No LLM. Lists the entities whose current grounding hash differs from their
artifact's, with the reason (`grounding changed`, or `no artifact` when the
pass has not produced one), and a count per pass. `--entities` takes the same
clauses as `calli index`. An entity counts as up to date when an artifact of
any model has the current hash; the passes decide per model, so with
per-model routing an entity can be listed as up to date here while the pass
would still derive it for a model that has no artifact. `calli stale` always
uses the default grounding mode (`full`); it has no `--grounding` flag.

`--why` prints the previous and the current block. The previous block is read
from the Layer-2 cache entry the artifact was derived under (the block is
stored with it); when that entry is gone, or the artifact pre-dates
migration 020, it prints `previous block not recorded` next to the current one.

`calli facts import` ends with
`N entities now have changed grounding; run `calli stale <corpus>` to list them`
when the import changed the grounding of entities that already have a purpose.
`calli index --estimate` applies the same skip rule, so after an import its
candidate count equals the stale count.

## CLI

```
calli corpus set <corpus> <key> <json-value>      # role, address_mask, cpu_spaces
calli facts import <corpus> <path>... [--prune]   # prints added/changed/unchanged/retracted/rejected
calli facts list <corpus> [--kind k] [--topic t] [--json]
calli facts show <corpus> <fact-id>
calli link addresses <collection>
calli stale <corpus> [--pass p] [--entities spec] [--json] [--why entity]
```

The MCP tool `list_facts {corpus_id, kind?, topic?}` lists facts; fact
scholia also appear in `list_scholia`.

## Worked example (`toy16`)

A fictional `toy16` platform. The game corpus is a decompiled C project in
which `FUN_00001000` writes `RAM_ff0010` and reads `_DAT_00c00004`, and
`FUN_00003000` reads `DAT_00a10001`. The reference corpus holds a facts file:

```json
{"format": 1, "facts": [
  {"id": "io.video-control", "kind": "variable", "summary": "Video control port",
   "data": {"space": "io", "address": "0xC00004", "size": 2},
   "confidence": "confirmed", "evidence": ["manual"]},
  {"id": "io.version", "kind": "variable", "summary": "Version port; low bits hold the region",
   "data": {"space": "io", "address": "0xA10001", "size": 1},
   "confidence": "confirmed", "evidence": ["manual"]},
  {"id": "variant.region-bits", "kind": "variant", "summary": "Region bits in the version port",
   "data": {"variant": "region", "affects": ["io.version"]},
   "confidence": "confirmed", "evidence": ["manual"]}
]}
```

```
calli corpus set game address_mask '"0xffffff"'
calli corpus set game cpu_spaces '["rom","wram","io"]'
calli corpus set toy16-ref role '"reference"'
calli facts import toy16-ref toy16-facts.json
calli facts import game game-facts.json
calli link addresses toy16-collection
```

Afterwards the `entity` tool for `DAT_00a10001` in `game` shows the reference
entity `io.version` and the variant `variant.region-bits`; `entity var.counter`
(a game fact at `0xFF0010`) resolves to `RAM_ff0010`.
