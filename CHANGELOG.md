# Changelog

All notable changes to the Doria Language Server and official editor integrations are recorded here.

This project follows the Doria toolchain CalVer.

## Unreleased

- Rename changes a parameter everywhere the project names it: its declaration,
  its uses, the labels of named arguments in other files, the property a
  constructor parameter declares, and the same parameter of every method that
  overrides or implements the method. It used to miss labels in other files and
  the uses of a promoted parameter, and left programs that did not compile.
  Find references and go to definition follow the same places.
- Rename and find references cover names written in closure bodies, `with`
  captures, closure parameters, `foreach` bindings, default values, constants
  of traits, writes to a property with a `set` hook, and calls of a property
  that holds a function. Enum payload fields rename with their named arguments.
- The editor no longer offers to rename what something else names:
  `__construct`, `__destruct`, the `message` of an error, a property that an
  interface requires, and a property or constructor parameter that overrides
  an inherited one.
- Renaming a function or method that is called inside a string, as in
  `"{title($page)}"`, changes only its name. It used to replace the whole call.
- Completion inside `declare(` offers `unsafe`, the one setting it accepts.
- Renaming a foreign function keeps the C function it calls. When the name was
  also the C symbol, the editor adds `#[LinkName("...")]` with that symbol.
- Completion after `->` lists every member of arrays, `List`, `Dictionary`,
  `Set`, `Queue` and the other collections, with its signature and what it
  does. Members that change a collection are offered only where the collection
  is writable. Completion also lists the core contracts, such as `Comparable`
  and `Iterable`.
- Hovers describe `for`, `break`, `continue`, `$this`, type parameters, the
  namespaces in a grouped `use`, and what each core contract is for. A method
  called through an interface or a type parameter shows the comment written on
  its declaration. Go to definition works on type parameters.
- Unsafe code and foreign functions have editor help everywhere the language
  has them:
  - Hovers describe `unsafe`, `extern "C"` blocks, foreign functions, structs
    and unions, `declare(unsafe: ...)`, and every type in `Doria\Std\Ffi`:
    pointers, C boundary types, owned foreign strings and handles. A foreign
    function shows the C symbol it binds and its library; a foreign struct or
    union shows its size and alignment.
  - `ArrayRegion<T>` and `WritableArrayRegion<T>` have hovers, completion and
    signature help.
  - The `@safety` text of an unsafe function or an `extern "C"` block appears
    as **Safety** in hover, completion and signature help, so the caller's
    obligations are visible where the call is written.
  - Members that take type arguments, such as `Pointer::cast<int32>($address)`,
    show the types of that call.
  - Foreign fields work with go to definition, find references and rename,
    including the named arguments of a construction in another file.
  - Documentation templates add `@safety` for unsafe and foreign functions and
    `@var` for foreign fields.
  - VS Code and JetBrains highlight the new syntax, and calls that state their
    type arguments.
- Types that need no import, such as `List`, `Dictionary`, `mixed` and `Error`,
  have documentation in completion, and the same hover inside a namespace as
  outside one.
- A hover says each thing once. A name used from another file could show the
  same documentation twice.
- Closure hovers name PHP output beside the debug and native targets. They said
  PHP output ran a closure only when the program's types and operations were
  supported; it runs every valid program.
- Hovers for the standard streams say what happens when a program starts without
  them, and the `panic` hover names the call path it prints.
- Attribute hovers show the targets an attribute accepts in words and what an
  attribute the compiler provides does. The hover of `#[Test]` says that
  `baton test` runs the function.
- VS Code keeps the colors of a line that holds a long function type. A type of
  about 20 characters or more could leave its whole line without colors. A
  grouped `use` that spans several lines is colored as an import.
- Removed: rename on members the compiler provides, such as `$list->count`. It
  rewrote the use and left a program that did not compile.
- Removed: the compiler's internal members and bodies from the hovers of
  standard-library types, and the heading "Declared compiler-known contract".
- Removed: highlighting of `Ptr` and `MutPtr` as types. The language names them
  `Pointer` and `WritablePointer`.
- VS Code and JetBrains highlight a float literal with an exponent, such as
  `1e20`, `1E20`, `1.5e-3` or `1.5e+3`, as one number. VS Code left `1e20`
  unhighlighted and JetBrains split it into a number and a name. An
  exponent with no digits, such as `1e`
  or `1.5e-`, is shown as invalid, as the compiler rejects it.
- Diagnostics follow compiler c322d11. The editor now checks:
  - unsafe code and foreign functions: `unsafe`, `extern "C"` blocks,
    foreign structs and unions, C-callable functions, `Doria\Std\Ffi` and
    `declare(unsafe: "deny");` (E0785 to E0809 and E0813 to E0817);
  - array regions over every element type, and E0528 for `copyFrom` when the
    elements can be neither copied nor cloned, including an unconstrained
    type parameter;
  - an element read from an array or collection that may hold `null`: it
    stays nullable until the program checks it;
  - type arguments stated at a call, such as `first<int>($values)` (E0811
    and E0812);
  - `foreach` over byte and array regions, and E0810 for a value `foreach`
    cannot walk;
  - a default on a `writable` parameter, which lends the caller's storage
    and so cannot have one (E0818);
  - byte and array regions kept in a class property, in an enum case or in a
    collection, and what each of them borrows;
  - float literals with exponents, and L0001 for an exponent with no
    digits;
  - array and collection literals of values made by `from`, such as
    `Money[] $prices = [Money::from(2)];`, which it accepts.
- Diagnostics follow compiler 8d3c019: a `writable` foreach over a readonly
  collection reports E0201 in the editor, and a promoted constructor
  parameter may be `take writable` to own a writable property.
- The IntelliJ **New > Doria Class** dialog lists the parent types the new
  class may name. **Extends** is a list of open classes and **Implements**
  adds interfaces from a searchable list; both used to be typed by hand,
  so a typo, a final class or an unreachable type was accepted. The lists
  come from the new `doria.supertypeCandidates` workspace command, which
  applies the compiler's package visibility (`doriac`'s
  `visible_packages`): the class's own package and its direct
  dependencies, development dependencies under `autoload-dev`, and nothing
  `internal` to another package. Types in the new file's namespace are
  written by short name, others by their absolute name, and a generic type
  is written with its parameter names for the author to replace. The
  dialog's keyword check now uses the compiler lexer's keywords from the
  same command. The compiler pin moves to doria 9116588, which makes the
  visibility rule public.
  - Removed: the dialog's own reserved-word list. Words the lexer does not
    reserve, such as `goto`, `print`, `async`, `mixed` and `array`, are
    accepted as names, as the compiler accepts them.
  - Without a running language server, or in an IDE without LSP support,
    the parent type lists are empty, names are checked only as identifiers,
    and the dialog says why; the class can still be created.
- Completion after `implements`, `uses` and `extends` offers the public
  types of the package's direct dependencies by absolute name. It offered
  only the package's own types and imported names before.
- A compiler warning no longer stops analysis: it is published at Warning
  severity while hover, signature help, completion and navigation keep
  answering for the file. The compiler pin moves to doria f516aec, where
  only an error fails checking.
- Completion asks the compiler what may be written at the cursor
  (`doriac::syntax::completion_context`) and offers only the keywords its
  parser accepts there. The server's token heuristics for completion sites,
  type positions, operands and constructor parameters are removed, and so
  is its own keyword list. Typing a statement no longer offers `class` or
  `xor`; after a complete operand only operators are offered; after
  `class Window` only `extends` and `implements`; at a name being declared
  no existing name. Replaying the `tui` example one keystroke at a time,
  popups headed by a keyword the user was not typing fell from 182 to 6,
  each a tie where both words fit the typed prefix (`c` for `class` and
  `const`), and no word ends with Enter inserting something else.
  `break` and `continue` are offered only inside a loop, and constructor
  roles (`internal`, `override`, `parameter`) only in a constructor's
  parameters. After `?`, in type arguments and at every other type
  position, types are offered, and after `new` only class types.
  - Removed: the words the compiler does not lex as keywords are no longer
    offered. These are `async`, `await`, `spawn` and `scope` (reserved) and
    `get` and `set` (not keywords). The
    "planned Doria keyword" detail is gone with them.
  - Removed: `object` and `resource` are no longer offered, `void` only as
    a return type, and `null` only where an expression may begin.
- After `use`, `namespace` or a `\`, completion offers the next segment of
  the names the document can reach: the package's namespaces and
  declarations, and the compiler-known standard-library symbols. A
  `namespace` declaration's name offers namespace segments only. It used to
  offer the general list there.
- Hover and signature help for `Doria\Std\Term` show the public
  constructors `new Size(int $columns, int $rows)`,
  `new Position(int $column, int $row)` and
  `new KeyModifiers(bool $control, bool $alt, bool $shift)`, and static
  completion on `KeyModifiers::` offers `none`.
- A project inside WSL opened in a JetBrains IDE from build 263 (PhpStorm
  2026.3) is served by the `doria-lsp` installed in that distribution
  (`~/.cargo/bin/doria-lsp`, or a configured language server path inside
  it). The IDE runs it there, so Baton discovery and file paths are the
  distribution's own. The plugin used to hand WSL the Windows `doria-lsp.exe`,
  which could not start (os error 2). When the distribution has no server, the
  plugin reports how to install one. The Baton path setting applies only to
  local projects; a WSL project finds `baton` on the distribution's PATH.
  Earlier IDE builds still run the Windows server for a WSL project. Baton
  cannot run on the `\\wsl.localhost` share, so the server's notice now
  says to open WSL projects in PhpStorm 2026.3 or later, or in VS Code
  connected to WSL.
- The JetBrains plugin registers its five bundled file templates (Doria File,
  Class, Interface, Enum and Trait). Creating a Doria class or enum logged
  "Unknown bundled file template" as a SEVERE plugin error.
- Completion offers nothing inside a comment or a string. Typing prose
  opened the full keyword list, so Enter at the end of a word inserted
  `writable`, `interface` or another keyword the user never typed. Replaying
  the `tui` example one keystroke at a time, popups headed by an unwanted
  keyword fell from 383 to 182, and words where Enter would insert a
  different item from 7 to 1.
- The JetBrains plugin ships a description for each of its intentions (Use
  import, Generate missing method, Generate missing function). Without them
  the IDE logged a SEVERE plugin error naming `DoriaImportIntention` and
  reported it as a plugin failure.
- String hover and completion read the compiler's String surface table
  (`doriac::string_surface`); the server's own copy is removed. After `->` on
  a string, completion offers `displayWidth` (Decision 0146) and `graphemes`
  (Decision 0147, an `Iterable<string>` of grapheme clusters) beside
  `length`, `byteLength`, `isEmpty`, `bytes` and `byteRegion`, and hover
  shows each one's declared signature and documentation. A member the
  compiler accepts but does not run yet, `$text->codePoints`,
  `String::compare` and `String::compareIgnoreCase`, is not offered. A
  null-safe access such as `$text?->length` hovers as the declared
  `int $length`.
- Pinned the compiler to `2ac9a06869360f4be8252fc569230a2d43a4dc84`. PHP
  `mb_strwidth` reports E0461 with the help "write `$text->displayWidth`". A
  PHP string call with a named argument, such as `substr("abc", offset: 1)`, is no
  longer offered the rename quick fix to `String::slice("abc", offset: 1)`,
  which would fail with E0516; the E0461 error and its Doria spelling are
  unchanged.
  A diagnostic's documentation link now opens the versioned page on the
  documentation host, `https://docs.dorialang.org/v2026.3.1/diagnostics/<code>`,
  in place of `https://dorialang.org/docs/diagnostics/<code>`. The compiler
  builds the link; the server passes it through.
  The pin also carries changes that do not reach the editor: a terminal wait
  no longer reports a timeout early to a caller waiting indefinitely, and the
  compiler's diagnostic catalogue holds a documentation entry for every code
  in use (Decision 0145, `doriac explain`), which the server does not show
  yet.
- Typing a lone `:` or `>`, as in `function render():` or `$a > $b`, no
  longer opens completion. Both are trigger characters only so that `::`
  and `->` do. At a type position (a return or parameter type, `catch (`,
  `throws`, `is`) completion offers only types; after `new`, only classes it
  can construct. `and`, `or`, `xor`, `is`, and `as` are offered only after a
  complete operand, so they no longer head the list where an expression or
  a type begins. While the file is mid-edit and does not parse, completion
  still offers the classes it declares and the names it imports.
- Completing with the cursor inside a name replaces the whole name, so
  choosing `describe` at `$this->des|cribe` no longer leaves `cribe` behind.
  An editor that supports insert-and-replace completion (JetBrains IDEs:
  Enter inserts, Tab replaces) gets both ranges and applies its own choice.
- Signatures show parameters as declared, also for declarations in files
  that are not open: defaults with their value, `int $width = 120` instead of
  `int $width` (or `= ...` in the open file), and a constructor parameter's
  role, `internal writable int $x = 0`. The compiler now reports each
  parameter's default as authored.
- On Windows, diagnostics and locations for project files that are not open
  use the same `file:///C:/...` URI the editor uses for that file. They were
  published under the verbatim `\\?\C:\...` path that path canonicalization
  returns, as `file:////%3F/C:/...`, which no editor matches. UNC shares map
  to `file://server/share/...`.
- Completion knows where the cursor is while code is still being typed.
  After `$this->`, `$this->x`, or `f($this->`, before the statement has its
  `;`, it offers only the receiver's members; it used to offer every keyword
  and global name, so typing `x` could insert `xor`. A `$` name offers only
  the variables in scope, including `$this` in an instance method, and `::`
  offers only static names. Members such as `toString`, `length`, and `share`
  are no longer offered as bare names, `__construct` and `__destruct` are no
  longer offered after `->` (the compiler rejects calling them, E0414), and a
  site with nothing valid yet returns an empty list that the editor asks for
  again on the next keystroke.
- Names declared in project files that are not open are no longer reported as
  unknown when Baton was not found or the project sits below the opened
  folder. On Windows the server finds the `baton.cmd` and `baton.bat` launchers
  through `PATHEXT`; a document opened inside a Baton project below a workspace
  root has that project discovered; a project that cannot be loaded raises a
  warning naming the cause and the remedy instead of an Info log line; and
  changing the Baton or language-server path in the JetBrains or VS Code
  settings restarts the server.
- Hovering the class name in `new Application(...)` shows the constructor that
  expression calls, such as `function Application::__construct(take
  ApplicationConfig $config)`, with its documentation, including for classes in
  files that are not open. Constructor signatures no longer end in `: void`,
  and project classes declared in other files no longer read "Compiler-known
  Doria class".

- Pinned the compiler to `b02a8f02070cbcf492383c6f5f2bd393b26334a1`
  (Decision 0144). `List<T>` and `T[]` have `get(int $index): ?T`, with hover
  text for both. `??` after a value that is never null, such as an index read,
  is reported as E0782 in the editor instead of failing later in a build; its
  help names `$sequence->get($index) ?? $fallback`.
- Pinned the compiler to `65cbe7c534672c53c256c4c5a83f1f19525ffaf5`, where the
  padding argument of `String::padStart` and `String::padEnd` defaults to one
  space. Their hovers show `string $padding = " "`.
- Pinned the compiler to `1d8d0f14c89d092667ee5ad92dd76150de9b639c`. A call
  to a PHP string function now names its Doria spelling for 42 functions
  instead of seven: `str_pad` reports `String::padEnd` and `String::padStart`,
  and `strlen` reports `$text->byteLength` and `$text->length`.
- Pinned the compiler to `76fb2952d78dae45352fec435f96f6b74e241fda`, which
  accepts every local declaration form in a `for` initializer (Decision 0143).
  `for (writable int $row = 0; ...)` no longer shows three parser errors. The
  shared fixture `editors/fixtures/for-typed-initializer.doria` holds the
  typed, grouped and `let` forms; the server reports no diagnostics for it.
- Synchronized the language server with Stage 46, the terminal layer, and
  pinned the compiler to `61e314503a64cedf708d256b3c88c3d7db1cef60`. Hover explains the inline Copy values of
  `Doria\Std\Term` (`Size`, `Position`, `KeyModifiers`, `Style`) and the
  watch values of `Doria\Std\Io` (`WatchKey`, `WatchSource`) from the
  compiler's `InlineValueKind`; `TransferCompletion` hover covers `Ready`, and
  the standard-stream hover names `isInteractive`. The shared fixture
  `editors/fixtures/stage46-terminal.doria` is a terminal program that watches
  its `RawMode` in a transfer group; the server reports no diagnostics for it.
- Pinned the Rust toolchain to 1.98.1 in `rust-toolchain.toml`, the release the
  pinned compiler is validated with. Every CI and release job installs it with
  `rustup toolchain install` and no toolchain name, and
  `scripts/check_rust_toolchain_authority.php` rejects workflows that install
  or select another stable Rust.
- Synchronized the language server with Stage 36a and pinned the compiler to
  `4670b18febc4a45d6729042d629d693e930b3489`. Hover and completion use
  compiler facts for conditional capabilities, generic enums, inline Copy
  values, retained borrows, consuming receivers, and owned-field extraction.
  Removed name-only property recovery for generic compiler-supplied classes;
  member lookup now requires the checked receiver application.
- Added tooling coverage for Stage 36a standard-library APIs, including
  streams, readiness and pending transfers, buffered adapters, files, child
  processes, cancellation, and time. String `byteRegion` and region bulk-copy
  members use compiler intrinsic metadata. Both editors recognize reserved
  spellings in member positions, and semantic tokens use parser name spans.
  The shared fixtures cover accepted syntax and compiler diagnostic fidelity.

- Removed the obsolete property-hook absence and future-work assertions from
  the indexed-foreach/scalar guard, retaining its existing contracts. A dedicated
  hook guard checks compiler-owned metadata projection, traversal, and regression
  coverage. Replaced the gate-preservation regression and removed `E0764`
  allowances from valid-hook tests: public hook acceptance now requires zero
  compiler and LSP diagnostics. Updated shared fixtures and hover text for
  parent-then-child backing initializers, with the child replacing the inherited
  value in the reused field without calling setters. Pinned the compiler to the
  final Stage 36 source revision `f500042e1546a7282311423c31164131536ed1e1`,
  including completion evidence with unchanged compiler code.
- Hook hover and completion consume compiler backing-field identities and
  distinguish lent results from owned results retaining a source loan. Removed
  the blanket claim that computed overrides cannot retain inherited storage.
  Direct callable-property invocations use compiler-selected accessor identity
  for hover, navigation, and semantic tokens, alongside ordinary property reads.
  Callable-call traversal preserves references in the callee and arguments,
  including grouped property invocations.
  Protocol regressions check E0769/E0770 diagnostic fidelity. Constrained
  generic receiver completion now consumes compiler-owned scoped member
  surfaces, sharing interface presentation and access filtering without inferring
  constraints. Local-compiler regressions cover separate lexical scopes,
  compatible and conflicting intersections, Error messages, and shared-wrapper
  forwarding while preserving receiver access restrictions.
- Corrected collection-callback effect fixtures to perform actual input when
  asserting ambient I/O, and also check pure callbacks without invented I/O.
- Clarified method hover's **Source Dispatch** label in standalone and indexed
  analysis. It describes the source contract, not optimized machine-code shape.
- Pinned the language server to the final Stage 35a optimizer-contract revision.
- Updated the VS Code packager's locked `qs` dependency within its existing
  version range to address reported denial-of-service advisories.
- Namespace suggestions ignore wrongly typed Baton autoload fields without
  throwing, preserve valid development mappings, and reject partial mappings
  recovered from malformed TOML.
- Removed unrelated cross-stage status assertions from historical tooling
  guards. Each retains its own contract checks; Stage 35 documentation checks
  reside in the Stage 35 composition guard.
- Added Stage 35 core-contract, public-iteration, and trait-composition tooling.
  Retained `borrow` sources, readonly iterator results, specialized composed
  members, and alias identities use compiler facts for hover, completion,
  navigation, references, and conservative rename.

- Added Stage 35 Slice 2 interface-runtime tooling. Erased and narrowed members,
  generic signatures, named arguments, effects, and authored definitions use
  compiler contract facts. Error subinterfaces expose their stored message;
  shared owners and access leases preserve their distinct member capabilities.
  Unsaved and cross-package tests cover contract navigation and UTF-16 ranges;
  both editors share an executable six-family interface fixture.

- Fixed Baton-project parent and override completion, contract navigation across
  shared workspace dependencies, and ordinary type completion inside generic
  interface and trait arguments. Shared declarations and edits are deduplicated
  without losing their per-graph compiler identities.

- Implemented Stage 35 Slice 1 tooling: generic interface and trait signatures,
  canonical requirement origins, checked implementations, declaration-context
  completion, and parsed adaptation navigation. References preserve coalesced
  origins; rename refuses incomplete contract families. Cross-package indexing
  retains the compiler's actual analysis graph, including dependency sources.
  VS Code and IntelliJ present `uses` and `insteadof` without checking composition.

- Added tooling for the post-Stage-34 indexed-foreach and scalar-display
  correction. The server projects compiler-owned foreach semantic facts into
  distinct Zero-Based Sequence Index and Dictionary Key hovers, preserves value
  access and variable semantic tokens, and forwards unsupported-family and
  Decision 0133 explicit-binding diagnostics and fixes unchanged. Every foreach
  binding remains explicitly typed; inferred types only drive compiler fixes.
  Interpolation and `%s` remain string
  materialization; no primitive `toString` or scalar-cast completion was added.
- Added tooling for the post-Stage-34 constructor-parameter-role correction.
  The server consumes compiler-owned promoted, inherited-override, and
  constructor-only roles; preserves them in hover and signatures; offers named
  arguments and constructor-scoped `parameter` completion; keeps parameter and
  property identities distinct; and refuses property-family rename unless the
  complete edit is provably atomic. VS Code and IntelliJ now present the accepted
  `parameter` keyword while retaining invalid-placement fixtures.
- Completed Stage 34 tooling for single class inheritance. The server now pins
  the final Stage 34 compiler, consumes compiler-owned class hierarchy, virtual
  method family, direct-parent, inherited-member, and callable-contract facts,
  and projects them into `extends`, override, and `parent::` completion; hierarchy
  hover and navigation; conservative family-wide references and rename; and
  semantic tokens. Generated and dependency sources remain readonly, incomplete
  graphs refuse rename, and VS Code and IntelliJ recognize `open`, `override`,
  `extends`, and `parent` as presentation only.
- Completed Native Testing Foundation Slice 3 and the foundation tooling closure.
  The server now consumes compiler-owned typed matcher candidates for Test-module
  imports and expectation completion, renders collection and checked-Error hover
  contracts, exposes authored suite/test hierarchy through document and workspace
  symbols, preserves normal user navigation, and refuses fake definitions or
  unsafe renames. VS Code and IntelliJ continue to treat testing syntax as
  ordinary language presentation rather than maintaining matcher tables.
- Aligned the language server and official editor fixtures with Native Testing
  Foundation Slice 2. The server now pins the final Slice 2 compiler authority,
  projects exact compiler-owned `expect`, `fail`, `AssertionError`, `not`, and
  terminal matcher semantic tokens, forwards assertion diagnostics unchanged,
  and presents automatic `TestAssertion` effects without source `throws`.
  User-defined same-name symbols remain ordinary. The server still has no test
  parser, matcher type checker, or path-based scope inference. Slice 3 subsequently
  completed collection/Error tooling, completion, hover, and navigation.
- Aligned the language server and both official editor clients with Native
  Testing Foundation Slice 1. The server now retains compiler-owned behavioral
  suite/test facts and Baton/compiler source-scope context, publishes exact
  declaration and description semantic tokens for development sources, and
  established the compiler-fact boundary later used by Slices 2 and 3. No
  testing parser or source-path inference was added.
- Completed Stage 33 project tooling and Phase F by consuming Baton's strict
  schema-1 project document asynchronously, loading complete compiler graphs with
  unsaved overlays, indexing unopened and generated sources, refusing edits to
  generated and Git-cache sources, and retaining bounded partial-graph fallback.
  Aggregate workspaces are analyzed as isolated member dependency closures, so
  unrelated entrypoints cannot collide while declared dependencies remain navigable.
  Added debounced project watchers, manual refresh, and one Baton path override
  to both official editor integrations.

- Added compiler-resolved go-to-definition and conservative rename for local
  bindings and cross-file methods, properties, class constants, and enum cases,
  with standard LSP navigation and workspace edits exposed in both official
  editor integrations.
- Preserved compiler error severity for unresolved function and method calls,
  and added explicit LSP refactor actions that generate conservative free,
  instance, and static callable stubs in VS Code and JetBrains editors without
  presenting inferred edits as compiler-approved automatic fixes.
- Completed Stage 32 tooling by pinning the typed-attribute compiler and using
  its schemas, canonical identities, bound constant values, and source spans for
  scoped marker/schema and named-argument completion, typed metadata hover,
  semantic tokens, cross-file navigation/references, and conservative class and
  constructor-parameter rename. Added accepted/rejected shared fixtures and
  presentation-only VS Code and IntelliJ regressions. `Test`, `PHPExport`,
  processor execution, and runtime reflection remain deliberately inactive.
- Aligned diagnostics and semantic hover with the ambient canonical I/O and
  fallible-finalizer correction. Canonical I/O retains checked runtime transport
  without source `throws`; required effects remain explicit, finalizer Errors
  flow to enclosing contexts, and `E0632` remains historical and reserved.
- Completed Stage 31 tooling integration by pinning the final build-plan
  compiler, analyzing each open workspace package through a reusable partial
  compilation graph, and adding compiler-backed cross-file definition,
  references, conservative rename, rich hover, same-namespace completion,
  multi-source diagnostics and fixes, include facts, incremental invalidation,
  and stale-result clearing. This partial-graph path remains the Stage 33 fallback
  when authoritative Baton project discovery is unavailable.
- Completed Stage 31 Slice 1 editor alignment: pinned the namespace-aware
  compiler, assigned synthetic package identities by longest workspace root,
  indexed compiler-owned canonical symbols across open documents, and added
  namespace/import/include hover, completion, references, conservative rename,
  semantic tokens, highlighting, diagnostics, and UTF-16 regression coverage.
  This established the open-document index that Slice 2 subsequently moved onto
  the compiler's partial compilation graph.
- Pinned `doria-lsp` to the final integrated Stage 30 compiler and preserved
  exact structural function identity through `mixed` and nullable narrowing in
  semantic hover, including captured bindings and compiler-owned ownership
  diagnostics.
- Aligned `doria-lsp` with Stage 30g `List<T>::map`, `filter`, and `reduce`,
  including receiver-scoped completion, compiler-specialized semantic hovers,
  and compiler-owned algorithm diagnostics. Other collection families do not
  receive these algorithms.
- Aligned `doria-lsp` with Stage 30f PHP compatibility closure execution and the
  final Stage 30e compiler corrections. Valid closures are diagnostic-free in
  ordinary target-neutral editor analysis; semantic hovers identify guaranteed
  debug/native execution and describe PHP closure lowering without claiming that
  target-neutral analysis proved every surrounding operation PHP-compatible.
- Re-seed local-compiler runner lockfiles from the canonical workspace lock so
  installed-toolchain refreshes cannot reuse an incompatible generated lock.
- Aligned `doria-lsp` with Stage 30c ownership, lifetime, and escape analysis,
  including compiler-owned diagnostics and review-only fixes plus semantic
  closure ownership, capture acquisition, invocation, and escape hovers.
- Pinned `doria-lsp` to the constructor-rooted writable-path and owned-property
  correction, including compiler-owned diagnostics for readonly or uninitialized
  paths, borrowed move values, and overlapping transfers.
- Aligned `doria-lsp` with Stage 30b semantic function types, capture diagnostics
  and safe fixes, semantic callable hovers, and the narrowed execution-only
  `E0641` boundary while leaving closure execution unavailable.
- Completed Stage 30a editor alignment for structural function invocation modes,
  parameter ownership, checked effects, grouped nested types, and callable-value
  calls while preserving the compiler-owned `E0641` semantic boundary.
- Established the standalone Doria Language Server repository structure.
- Moved the VS Code and IntelliJ editor clients and shared syntax fixtures under one owner.
- Added cross-editor highlighting guardrails, CI, contribution guidance, architecture documentation, and release guidance.
- Migrated `doria-lsp` and its protocol tests from the compiler repository onto a commit-pinned `doriac` dependency.
- Added Linux, macOS, and Windows CI plus native release archives for x64 and arm64, with packaged VS Code and IntelliJ artifacts.
- Added functional IntelliJ formatting for language-specific indentation, tabs, spacing, braces, and preserved blank lines, with platform regression tests.
- Kept nested list and dictionary expressions inside attribute highlighting in both VS Code and JetBrains editors, with shared fixture and lexer regression coverage.
- Added one target-based build command that prints server, VS Code, and IntelliJ artifact paths and can install `doria-lsp` globally through Cargo.
- Bundled the native `doria-lsp` executable in platform-specific VS Code packages, with stale path overrides ignored when resolving the server.
- Added the canonical Doria logo as the `.doria` file icon in VS Code.
- Fixed VS Code delimiter Enter rules so indentation follows the editor's spaces, tabs, and tab-size settings instead of inserting a literal `\t`.
- Added VS Code Run and Debug launch profiles that default to `baton run` for
  projects, with explicit standalone-file execution through `doriac run`.
- Removed IntelliJ's token-only unused-variable guess so referenced class
  properties are no longer incorrectly dimmed.
- Made IntelliJ builds produce exactly one clearly named installable plugin ZIP,
  including builds invoked directly through Gradle.
