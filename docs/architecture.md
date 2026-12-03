# Architecture

The library is organised around the following components:

| Component | Core module | Description |
|---|---|---|
| **ITM Syntax** | `src/syntax.rs` | Syntactic layer of ITM: `TableSyntax`, `Cell`, `Row`, `Subrow`, `Subtable` |
| **ITM Semantics** | `src/semantics.rs` | Semantic layer of ITM: `TableSemantics`, `CellDerivedItem`, `ContextDerivedItem`, interpretation actions and providers |
| **ATP Spec** | `src/spec.rs` | Formal ATP types: `TablePattern`, `SubtablePattern`, `RowPattern`, `SubrowPattern`, `CellPattern`, content specifications (`AtomicContentSpec`, `DelimitedContentSpec`, `CompoundContentSpec`, `ConditionalContentSpec`), item provider specifications, and interpretation action specifications |
| **ATP Matcher** | `src/matcher.rs` | Matches an ATP instance against an ITM instance; on success populates the semantic layer |
| **RTL Compiler** | `src/rtl/` | Compiles RTL DSL strings to ATP (`RtlCompiler`, hand-written parser following `grammar/RTL.g4`) |
| **ATP→RTL Serializer** | `src/rtl/` | Inverse direction: serializes a `TablePattern` back to an RTL string (`AtpToRtlSerializer`) |
| **Table Interpreter** | `src/interp.rs` | `TableInterpreter` derives a `Recordset` from an `InterpretableTable`; supports configurable `SchemaConstructionStrategy` and post-processing steps (`WhitespaceNormalization`, `FieldSplitting`, `SchemaReordering`) |
| **Recordset** | `src/recordset.rs` | `Recordset`, `Record`, `Schema` |

## Package map

```
ru.icc.regtab (reference layout; pyRegTab mirrors it in src/*.rs)
├── itm/
│   ├── InterpretableTable        — union of syntax + semantics layers
│   ├── syntax/                        — syntactic layer
│   │   ├── TableSyntax           — grid of cells
│   │   ├── Cell                  — cell with position, formatting, text
│   │   ├── Row / Subrow / Subtable
│   │   └── BoundingBox, GridPosition, CellColor, …
│   └── semantics/                     — semantic layer
│       ├── TableSemantics        — items + interpretation actions
│       ├── WorkingState          — mutable state during interpretation
│       ├── action/InterpretationAction
│       ├── item/                      — CellDerivedItem, ContextDerivedItem, ItemType
│       ├── operation/                 — RecOperation, AvpOperation, JoinOperation, FillOperation, PrefixOperation, SuffixOperation
│       ├── predicate/                 — DirectionalModifier, IntRange, …
│       └── provider/                  — ItemProvider, ItemFilter, TraversalOrder, …
├── atp/
│   ├── spec/                          — ATP formal types
│   │   ├── TablePattern / SubtablePattern / RowPattern / SubrowPattern / CellPattern
│   │   ├── ContentSpec (sealed) — AtomicContentSpec, DelimitedContentSpec,
│   │   │                          CompoundContentSpec, ConditionalContentSpec
│   │   ├── ActionSpec             — S_act = (op, ⟨S_prov¹, …⟩)
│   │   ├── ProviderSpec           — S_prov = (k, τ, κ)
│   │   ├── ItemFilterConditionSpec (sealed) — Bare / And / Or / Custom
│   │   ├── FilterTerm (sealed)    — all atomic spatial/content constraints
│   │   └── Quantifier, CellMatchCondition, StringExtractor, …
│   ├── AtpMatcher            — entry point for matching
│   └── match/                     — SyntaxMatcher, SemanticConstructor, MatchResult, …
├── rtl/
│   ├── RtlCompiler           — compiles RTL string → TablePattern
│   ├── AtpToRtlSerializer    — TablePattern → RTL string
│   ├── RtlCompileError
│   └── internal/                  — ATPBuilder, ProviderTemplateResolver, …
├── interpret/
│   ├── TableInterpreter      — 4-phase interpretation
│   ├── SchemaConstructionStrategy — RECORD_FIRST / …
│   ├── ActionApplicationStrategy  — ROW_FIRST / …
│   ├── MissingValueHandler
│   └── RecordsetTransformation    — WhitespaceNormalization, FieldSplitting, SchemaReordering, …
└── recordset/
    ├── Recordset
    ├── Record
    └── Schema
```

---

## Data flow

```mermaid
flowchart TB
    S["Source data"] --> TS["TableSyntax"]
    P["ATP pattern<br/>(ATP API or RtlCompiler.compile(rtl))"]
    TS --> M["AtpMatcher.match(pattern, syntax)"]
    P --> M
    M --> ITM["Optional&lt;InterpretableTable&gt;<br/>(syntax + populated semantic layer)"]
    ITM --> I["TableInterpreter.interpret(itm)"]
    I --> R["Recordset"]
```

If no complete syntactic candidate passes semantic construction, `AtpMatcher.match`
returns `Optional.empty()`. The Rust matcher lazily enumerates complete matches in
greedy order using hierarchical backtracking and branch-local match traces. A soft
semantic failure resumes the next candidate; internal errors are propagated.

The public Python API keeps `TableInterpreter.interpret` separate. For native
end-to-end callers, the internal `match_atp_with` candidate visitor also supports
rejecting a candidate after interpretation failure and continuing the same search.
No structure is written to the input until a candidate has been accepted.

A conservative fast path follows the first greedy path and accepts it only when no
continuation fails; otherwise it resumes the complete hierarchical search. The full
search keeps one mutable match trace and restores per-frame snapshots on backtracking,
so matched cells do not require per-branch heap nodes. Single-cell dispatch and early
exits avoid boxed iterator allocation as well. Fast row dispatch reuses a coordinate
buffer, and accepted cell pairs are released before structure application. Applying
subrows uses their natural order with a sorting fallback and skips only full-width
definitions that already match the current default structure.

---

## Interpretation phases

`TableInterpreter.interpret(itm)` executes four phases defined in Section 3.3 of the paper:

| Phase | What happens |
|---|---|
| **1. Initialisation** | Each cell-derived and context-derived item of type VAL/ATTR is entered into the working state with its string value |
| **2. Completion** | Interpretation actions are applied in operation-type order: FILL/PREFIX/SUFFIX → AVP → REC → CONCAT → JOIN (records are folded before they are multiplied); each action uses its providers to retrieve items relative to the anchor and updates the working state. With `num_threads > 1`, row/column indexes and action groups may be sorted in parallel, but provider evaluation and every working-state update remain sequential in the configured order. A violated CONCAT/JOIN precondition has no effect and is reported through `TableInterpreter.diagnostics()`. Cell-derived providers scan a spatial index over the items restricted to a statically derived candidate scope |
| **3. Extraction** | The live anchors of the working state (joined-away anchors excluded) are traversed to build the schema (attribute list) and generate records — one per item-based record, several per anchor after a JOIN. With `num_threads > 1`, consistency checks and record generation may run in parallel over disjoint read-only ranges; schema construction and record order remain deterministic |
| **4. Transformation** | Optional post-processing steps are applied: `WhitespaceNormalization`, `FieldSplitting`, `SchemaReordering` |

---

## RTL compilation pipeline

```mermaid
flowchart TB
    A["RTL string"] -->|"hand-written lexer +<br/>recursive-descent parser"| B["AST"]
    B -->|"ATPBuilder (RTLBaseVisitor)"| C["ATP objects<br/>(TablePattern, …, CellPattern)"]
    C -->|"ProviderTemplateResolver"| D["Resolved ProviderSpec instances"]
    D -->|"RtlCompiler (wraps transformations)"| E["TablePattern<br/>[+ List&lt;RecordsetTransformation&gt;]"]
```

The grammar lives at `grammar/RTL.g4` and is the **normative
specification of RTL**: alternative implementations (e.g. the pyRegTab hand-written
parser) do not have to generate their parser from it, but must pass the shared
[conformance corpus](https://github.com/regtab/pyregtab/blob/main/conformance/README.md) (`conformance/`), which pairs
every benchmark RTL string with its canonical serialized form and lists inputs that
must be rejected.

Named fragment definitions (`$name=[body]`) in the RTL preamble are resolved during the
`ATPBuilder` pass: each reference expands to a fresh pattern object (syntactic substitution).
Fragments are supported at all four pattern levels: cell, row, subrow, and subtable.

---

## ATP→RTL serialization

`AtpToRtlSerializer.serialize(TablePattern)` is the inverse of `RtlCompiler.compile()`: it traverses a `TablePattern` object graph and produces the corresponding RTL string.

```mermaid
flowchart LR
    A["TablePattern"]
    B["RTL string"]
    A -->|"AtpToRtlSerializer.serialize()"| B
    B -->|"RtlCompiler.compile()"| A
```

The round-trip property — serialize then compile gives back the original pattern — is verified in `AtpRtlRoundTripTest` for all 50 Foofah benchmark tasks (001–050).

**What is serialized:**

| ATP construct | RTL output |
|---|---|
| `SubtablePattern` with `Quantifier.ONE` and no condition | implicit (no `{ }`) |
| `SubtablePattern` with other quantifier or condition | `{ ... }q` |
| `RowPattern`, `SubrowPattern`, `CellPattern` | `[ ... ]q`, `{ ... }q`, `[ ... ]q` |
| `AtomicContentSpec` with tags | `VAL #'tag'` |
| `AtomicContentSpec` with extractor | `VAL = TRIM` |
| `ActionSpec` (avp, rec, concat, join, fill, prefix, suffix) | `'NAME'->AVP`, `(prov…)->REC`, etc. |
| `ProviderSpec` with traversal order | leading `-` / `^` / `-^` |
| `ProviderSpec` with cardinality | `{n}` / `*` |
| `RecordsetTransformation` settings | `<NORM>`, `<ANCH(n)>`, `<SPLIT("d")>` |

**Limitations:**

- Actions are emitted at the atom level (after `:`). Inherited action specs — those declared at subtable, row, or subrow level and merged down into `AtomicContentSpec.actions()` — are not reconstructed at their original level; they appear as cell-level actions in the output.
- `CellPredicate.custom` and `ItemFilterConditionSpec.custom` throw `UnsupportedOperationException` — only patterns without custom predicates can be serialized.

---

## Native core (pyRegTab)

In pyRegTab the entire pipeline after the Python call boundary is implemented
in Rust and exposed as the extension module `pyregtab._core` (PyO3 + maturin,
one `abi3` wheel per platform):

- the ITM syntactic layer is stored as an arena (flat vectors indexed by
  position) rather than an object graph; the Python `Cell`/`Row`/`Subrow`/
  `Subtable` objects are lightweight handles that keep the table alive;
- the sealed hierarchies of the Java reference implementation (`ContentSpec`, `FilterTerm`, `CellPredicate`,
  `StringExtractor`, …) map to Rust enums;
- the RTL parser is a hand-written lexer + recursive descent structurally
  following `grammar/RTL.g4` (the normative specification, pinned from
  jRegTab); conformance with the reference implementation is enforced by the
  shared corpus in `conformance/`;
- `AtpMatcher.match` and `TableInterpreter.interpret` release the GIL when the
  pattern contains no Python callbacks, so batch workloads can use thread
  pools; `TableInterpreter.with_num_threads(n)` additionally enables a scoped
  native pool for large independent interpretation phases;
- regular expressions are executed by the Rust `regex` crate (linear-time);
  the reference corpus uses no lookaround/backreferences.
