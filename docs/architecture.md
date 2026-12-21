# Architecture

## Purpose

The Doria Language Server repository provides one IDE-facing layer for all supported editors while keeping language semantics in the compiler.

```text
VS Code client --------\
                        -> doria-lsp -> reusable doriac services
JetBrains client ------/                 lexer / parser / checker / diagnostics

TextMate grammar ------> syntax presentation only
JetBrains highlighter -> syntax presentation only

VS Code launch profile -> baton run -> project entry selected from Baton.toml
```

## Ownership boundaries

### `doriac`

The compiler owns tokenization, parsing, semantic and type checking, diagnostic codes and spans, machine-applicable fixes, and the truth about whether a language feature is implemented.

This includes checked-effect contracts and classification. Ordinary reusable
callables declare escaping required effects, while the selected program
entrypoint may infer its effective escaping set. Canonical I/O effects are
ambient: they keep checked runtime transport without creating a source
catch-or-declare obligation. Source finalizers may replace a pending nonfatal
outcome with a checked Error, which then flows to an outer context. `E0632` is
historical and reserved. The server consumes the compiler's required/ambient
profiles and does not reproduce that analysis or suppress its diagnostics.

### `doria-lsp`

The server owns LSP transport, document state, UTF-16/UTF-8 position conversion, protocol capability negotiation, and conversion of compiler results into LSP diagnostics, completion, hover, and code actions.

That conversion is loss-aware. The compiler's primary diagnostic label supplies
the LSP range; secondary labels are exported as related information with UTF-16
positions; explanations and Help remain readable diagnostic detail; stable
codes, severity, kind, development-only status, cause identity, documentation
links, and structured fixes are retained. Duplicate and cause grouping stay compiler-owned. Only
Machine Applicable fixes become automatic code actions, so clients never guess
at a semantic correction. Equivalent diagnostic titles and primary-label text
are collapsed at this boundary so every client receives one concise message.

Import actions also remain compiler-backed. The server uses canonical global
symbol identity and reference roles to shorten a qualified occurrence, reject
alias collisions, and organize existing imports into class-like and non-class
blocks. Editor clients only present and apply the returned LSP workspace edit.

The server may organize IDE-friendly data but must not create a second semantic checker.
Each source has one compiler-backed analysis snapshot, with open documents also
retaining their editor version. Snapshots contain
diagnostics, symbols, and resolved source occurrences. Diagnostics and semantic
features consume that shared snapshot so an individual hover request does not
re-parse or re-check the document.

Stage 31 uses one compiler `CompilationSession` for each stable synthetic
workspace package. The longest matching root wins; documents outside all roots
receive isolated standalone packages, and namespace text never determines
package identity. Currently open text is supplied through an in-memory partial
build plan with project-layout authority explicitly unavailable. The compiler
graph owns canonical identities, cross-file resolution, include and semantic
dependency edges, diagnostics, and incremental invalidation. The bounded index
only projects those facts into definition, references, conservative rename,
hover, completion, and source-aware fixes. Open, change, save, close, and
workspace-folder events reanalyze the relevant open-source graph and republish
affected URIs. This partial mode remains the bounded fallback when authoritative
project discovery is unavailable.

In that fallback, a source declaring `main` with no includes or unresolved/global
references outside its own declarations and compiler-known symbols is a
self-contained program. Its compiler-authored syntax and symbol facts select an
isolated session and package identity, even inside an IDE workspace. Opening
other independent programs cannot introduce duplicate declarations or cross-wire
navigation and rename. Sources needing cross-file resolution retain the shared
partial graph. Baton-supplied project membership takes precedence over this
fallback classification.

Stage 33 adds complete project authority without a second project parser. Baton
runs asynchronously with offline project-discovery arguments and returns strict
schema-1 JSON containing its source inventory and compiler tooling build plan.
The server overlays unsaved buffers and, for an aggregate workspace, derives one
package-rooted dependency closure per member from that supplied plan. Each closure
uses a reusable complete compiler graph session, so unrelated member entrypoints
and declarations remain isolated while real dependency navigation remains intact.
The server indexes supplied unopened sources. Generated sources
and Git cache sources are navigation-only; workspace and path sources may receive
safe compiler edits. Editor file watchers debounce structural refreshes. Baton is
never invoked by hover, completion, or another per-request path, and the server
does not parse `Baton.toml` or `Baton.lock`.

Stage 32 attribute tooling is another projection of that compiler graph. The
server indexes compiler-owned attribute schemas, canonical class references,
constructor-parameter identities, bound constant values, targets, and source
spans. It does not parse or bind attributes independently and does not evaluate
their expressions. Completion therefore lists only visible marked schemas and
their remaining constructor parameters; hover presents typed metadata; and
definition, references, and rename retain the same Stage 31 graph-safety rules.
Compiler-known markers have no invented source definition and cannot be renamed.
Attributes remain metadata only: there is no runtime reflection, `#[Test]` does
not execute tests, and `#[PHPExport]` does not activate a bridge.

All three Native Testing Foundation slices follow the same ownership boundary.
`doriac` recognizes compiler-known `Doria\Std\Test` declarations, validates
their development-source scope, and supplies typed suite/test facts with exact
source spans. The server retains those facts and the source semantic context
from the Baton/compiler project graph, then projects declaration and description
semantic tokens. It does not parse behavioral declarations, recognize them by
raw spelling, or infer source scope from paths. Compiler-owned expectation symbols
are projected only when the compiler reports the exact canonical identity.
Assertion roots, `not`, terminal matchers, diagnostics, and automatic
`TestAssertion` effects likewise come from compiler facts rather than an LSP
testing parser. Slice 3 adds compiler-owned typed completion candidates,
collection/Error matcher hovers, authored suite/test symbols, and safe navigation.
User-defined same-name symbols remain ordinary, generated callables remain hidden,
and compiler-known Test members receive no invented definitions.

Stage 34 inheritance tooling follows that same ownership boundary. The compiler
supplies canonical class hierarchy records, exact inherited member identities,
virtual method roots and nearest overrides, direct `parent::` targets, and
specialized callable contracts. The server indexes those facts for open-parent,
override, and parent-member completion; hierarchy hover; exact and inherited
definition; virtual-family references; and conservative family-wide rename. It
does not parse an inheritance graph or reproduce override checking. Renames are
refused when a family is incomplete or requires edits to generated,
dependency-cache, or otherwise readonly sources. Stage 35 Slice 1 extends compiler
facts with canonical requirements, conformance and authored trait origins.
Requirement references navigate to all coalesced origins and checked concrete
implementations. Rename refuses incomplete multi-declaration families rather
than changing only part of a contract. Slice 2 consumes the compiler's interface
specialization and call facts
for erased member completion, signatures, and shared payload views. The compiler
also applies generic type substitutions for the server; no second requirement
resolver, runtime descriptor index, or conformance checker lives here. Slice 4
consumes the compiler's selected class members, adaptation candidates, effective
origins, obligations, and rename proofs. Expansion identity is retained inside
each analysis graph; only editor locations project back to authored spans.
Shared-source presentation is aggregated after that projection, while compiler
diagnostic causes are grouped within each graph before publishing editor ranges.
Alias names are distinct from original methods, and a shared source token is
renameable only when all checked composer contexts agree. Coupled exclusions
and incomplete contract families are not partially renamed.

Each source is indexed in every compiler analysis graph that contains it, including
dependencies shared by workspace members. Hierarchy completion uses that indexed
graph identity, not the workspace-folder URI. Navigation and rename join authored
locations by URI and byte range; graph-local SourceIds are never compared across
graphs. Shared dependencies contribute one source declaration, not duplicate
declarations or edits. Generic arguments in contract lists retain ordinary type
completion; unfinished declaration headers are recovered through the compiler parser.

Completion reads where the cursor sits from compiler tokens, not from whether
the buffer parses, because while a name is being typed it usually does not. A
name after `->` or `?->` is a member site, after `::` a static site, and a `$`
name a variable site. Each offers only what is valid there: the receiver's
members, the static names of the class or enum, or the variables in scope.
A return or parameter type, `catch (`, `throws`, and `is` are type sites
that offer only types, and `new` offers only classes it can construct.
Keywords and global names are offered only where no receiver precedes the
cursor, and binary operator keywords (`and`, `or`, `xor`, `is`, `as`) only
after a complete operand. `:` and `>` are trigger characters for `::` and
`->` alone; a lone `:` or `>` returns no items. To analyze an unfinished statement, the server replaces the partial
name with a placeholder and finishes the statement with the smallest repair the
compiler parser accepts (the text as it is, a terminating `;`, then the
brackets the statement still has open). When no repair parses or the receiver
cannot be resolved, the list is empty and marked incomplete so the client asks
again on the next keystroke. Site items carry a `textEdit` over the partial
name, so every client filters and replaces them the same way.

The post-Stage-34 constructor-parameter-role correction extends that projection,
not the editor's semantic authority. Compiler-owned `constructor_parameters` and
`property_families` identify promoted properties, inherited-property override
relationships, and constructor-only parameters. The server uses those identities
for hover, signatures, named arguments, member completion, definition,
references, and rename. Named argument labels are linked to their declared
parameter symbols after the complete source traversal, so forward calls do not
make references declaration-order dependent. An inherited override relationship
is navigation-visible but forces conservative rename refusal unless a complete
atomic property-family edit can be proven. No layout slot or second promotion
checker exists in the server.

Indexed foreach follows the same projection boundary. Compiler-owned foreach
semantic facts identify the iterable family, first-binding role and type,
value-binding type and access, and source spans. The server uses those facts for
Zero-Based Sequence Index and Dictionary Key hover plus ordinary variable
semantic tokens; it does not parse or type-check foreach again. Compiler
diagnostics and Machine Applicable fixes remain unchanged. Decision 0133
requires every foreach binding to be explicitly typed; inferred compiler facts
support diagnostics and insertion fixes but never make omitted source types
valid. Scalar interpolation
and `%s` are compiler-owned string materialization, so tooling adds no primitive
`toString` or scalar cast. Core contracts, public iteration, and trait composition
are implemented. Retained-source and
element-borrow hover uses compiler ownership facts; clients do not infer iterator
lifetimes.

Property-hook tooling uses compiler declaration facts,
callable traversal, accessor-call metadata, and composition surfaces. Hover and
navigation preserve accessor origins, receiver access, result ownership, and
checked effects; the server forwards compiler diagnostics unchanged.

### Editor clients

Clients start and supervise `doria-lsp`, translate native editor APIs to LSP
where necessary, and provide local file registration and lightweight syntax
presentation. The VS Code client also maps project launch profiles onto
`baton run`; Baton remains responsible for manifest discovery, entry-point
selection, builds, and toolchain selection. Direct `doriac run` is reserved for
an explicit standalone-file profile. Client-specific fallback behavior must
remain presentation-only.

The official clients likewise do not implement testing semantics. They render
the server's compiler-backed semantic tokens and diagnostics; local TextMate and
IntelliJ tokenization remains presentation-only.

Released editor packages bundle the `doria-lsp` built from the same repository
revision. VS Code packages one native server per platform-specific VSIX; the
JetBrains plugin packages all supported native servers and selects by host OS and
architecture. Users never select a compiler: the compiler is an implementation
dependency embedded in the bundled server. Explicit paths and environment
overrides exist only for language-server and compiler development.

Both official clients expose one Baton path override. It is passed as
`DORIA_BATON_PATH`; otherwise the server uses the version-matched installed
component or `PATH`. On Windows every candidate is tried with the `PATHEXT`
extensions, so the `baton.cmd` launcher Baton ships as (and `baton.bat` from a
source checkout) resolves; an override without an extension does too. Because
the server reads both paths only when it starts, changing either setting
restarts the server.

Discovery runs at each workspace root and, when a document opens inside a
Baton project below an opened folder, at that project too, so opening a folder
of several projects analyzes each with its full source set. A Baton workspace
root already covers its members and is not discovered twice. When discovery
fails for a directory that contains `Baton.toml`, the server falls back to the
open documents and shows a warning that names the failure and the remedy,
because names declared in unopened files would otherwise be reported as unknown
with no visible cause. Clients watch manifests, locks, Doria source creation and
deletion, generated output, and private inventory changes, and they expose an
explicit project refresh command without performing discovery on the UI thread.
After discovery, the server maintains bounded watchers rooted at the exact
package paths supplied by Baton; it never watches the global dependency cache as
one recursive root.

### Syntax highlighters

The TextMate grammar and IntelliJ lexer are deliberately local and fast. They classify tokens using syntactic context for visual presentation, including arbitrary function and method calls. They are not a substitute for semantic tokens or compiler diagnostics.

## Shared fixtures

`editors/fixtures/latest-tokens.doria` exercises accepted and planned presentation vocabulary, including namespace, individual/aliased/grouped imports, include syntax, Stage 34 `open`/`override`/`extends`/`parent` forms, and accepted constructor `override`/`parameter` roles. `editors/fixtures/foreign-functions.doria` is a complete valid program with every form of unsafe code and foreign declaration; the server tests, the TextMate grammar test and the IntelliJ lexer test all read it. `editors/fixtures/stage32-attributes.doria` and `stage32-attributes-rejected.doria` preserve the accepted attribute/comment boundary and malformed or semantically rejected examples. `editors/fixtures/native-testing-slice2.doria` and `native-testing-slice2-rejected.doria` preserve the compiler-owned expectation surface and its rejected boundaries without adding editor-side semantics. `editors/fixtures/rejected-syntax.doria` ensures rejected PHP-shaped, preprocessor, wildcard-import, malformed-group, computed-include, constructor-role placement, and nested-directive syntax does not accidentally look accepted.

Both editor implementations must be checked against the same fixtures and token inventory.

## Compiler dependency

The standalone server depends on `doriac` at an exact Git commit recorded in `Cargo.toml` and `Cargo.lock`. Default compiler runtime bundling is disabled because the language server needs reusable frontend services, not native runtime artifacts.

Compiler updates are deliberate compatibility changes: update the pinned revision, run the complete server and editor validation, and confirm the advertised Doria toolchain version before release. The server source may adapt compiler diagnostics to LSP structures, but compiler-owned syntax and semantic behavior must stay in `doriac`.

See [semantic-hover.md](semantic-hover.md) for the hover payload, fallback behavior,
and the first semantic-navigation slice.
