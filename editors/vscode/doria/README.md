# Doria Language Support

This extension provides `.doria` language registration, TextMate syntax highlighting, attribute highlighting, editor bracket/comment behavior, and diagnostics from `doria-lsp`.

Editor releases track the Doria toolchain CalVer. The target toolchain release is `2026.03.1-canary`; the VS Code Marketplace manifest encodes it as the SemVer-compatible `2026.3.1-canary` because its required `version` field does not permit a zero-padded numeric month.

Syntax colors depend on the active VS Code theme. This extension improves Doria's TextMate scopes for cleaner highlighting, but it does not ship a custom color theme yet.

The extension uses the canonical Doria logo for `.doria` file icons and
contributes a Doria launch profile to VS Code's Run and Debug view.

New lines inside paired delimiters use VS Code's active indentation settings, including spaces versus tabs and the configured tab size.

Block comments follow VS Code's PHP-like editing behavior. Pressing Enter after
`/*` continues a leading-asterisk block. Pressing Enter after `/**` also requests
compiler-backed documentation tags from `doria-lsp`, including `@template`,
`@param`, `@return`, `@throws`, and `@var` where the next declaration requires
them. Doria's `internal`, `take`, and `writable` parameter modifiers receive
dedicated documentation scopes. The extension enables format-on-type for Doria by
default; users can still override `editor.formatOnType` in their settings.

Double-quoted interpolation uses the ordinary Doria expression grammar, so expressions such as `{left() + right()}` receive normal token scopes inside the string. Literal opening braces use `\{`; single-quoted strings remain non-interpolating.

The TextMate grammar recognizes accepted Stage 30a callable syntax: `fn` arrow
closures, anonymous `function` blocks, explicit `with` capture lists, structural
function invocation modes, parameter ownership, checked effects, grouped nested
types, and callable-value calls. `once` is an accepted invocation modifier;
`writable` and `take` retain their context-sensitive modifier scopes. This is
presentation only; `doria-lsp` publishes compiler-owned closure ownership,
lifetime, escape diagnostics, review-only fixes, and semantic hovers, together
with Stage 30 List-algorithm diagnostics and semantic facts.
Valid closures are diagnostic-free in editor analysis and execute through the
compiler's debug and native targets and its PHP output. Completion and concrete
semantic hovers expose `map`,
`filter`, and `reduce` on `List<T>` only; diagnostics remain compiler-owned.
Stages 30 through 33, Phase F, and the Native Testing
Foundation are complete. `doria-lsp` consumes
compiler-owned behavioral declaration facts and Baton/compiler source scope to
publish declaration and description semantic tokens in development sources. The
server also projects exact compiler-owned expectation symbols, typed matcher
completion, collection/Error hovers, authored symbols, diagnostics, and automatic
assertion effects. The extension does not parse tests, recreate matcher semantics,
infer tests from paths, or expose generated callables. Stage 34 single class
inheritance is complete. The grammar presents `open`, `override`, `extends`, and
`parent`; compiler-backed semantic tokens and `doria-lsp` own their meaning,
hierarchy completion, navigation, and conservative rename. Interfaces and traits
have checked declarations, conformance, erased values, and trait composition.
The server projects selected members, adaptation candidates, authored origins,
and conservative rename proofs; the extension does not compose traits.
Attribute colors remain theme-dependent presentation,
while `doria-lsp` supplies compiler-owned schema completion, typed metadata
hover, semantic tokens, navigation, references, rename, and diagnostics. The
extension does not implement attribute semantics, runtime reflection, testing
semantics, or PHP export behavior. Top-level
`internal` declarations retain ordinary declaration scopes with `internal` as a
modifier. The grammar does not implement package visibility, capture, callable,
or execution semantics.

Unsafe code and foreign functions are highlighted too: `unsafe` blocks,
expressions and functions, `extern "C"` declarations, foreign `struct` and
`union` types, the `declare(unsafe: "deny");` directive, and calls that state
their type arguments, such as `Pointer::cast<int32>($address)`. `struct` and
`union` are ordinary names everywhere else.

The grammar also presents the accepted constructor-only `parameter` keyword and
constructor `override` roles. Semantic meaning, role diagnostics, hover,
signatures, member completion, navigation, and rename remain compiler-backed
through `doria-lsp`; the TextMate grammar does not infer property promotion.

Indexed foreach uses the same compiler boundary. `doria-lsp` presents
compiler-owned Zero-Based Sequence Index and Dictionary Key roles, value access,
diagnostics, and fixes. The TextMate grammar keeps both bindings as ordinary
variables and implements no foreach checker. Decision 0133 keeps every binding
explicitly typed; inferred compiler facts only support diagnostics and insertion
fixes for omissions. Interpolation and `%s` do not cause
the extension to invent primitive `toString` or scalar-cast completion.
Property-hook highlighting follows Doria syntax; hover and navigation use
compiler-owned accessor facts, with compiler diagnostics forwarded unchanged.

Compiler-backed hover separates required source `throws` effects from the exact
ambient canonical I/O effects transported at runtime. Ambient I/O does not require
source declarations, including in source `finally` blocks; escaping finalizer
errors follow compiler-owned precedence rules. `E0632` is historical and reserved.
The TextMate grammar performs presentation only and does not classify effects or
analyze finalizer control flow.

## Install the VS Code extension

From the repository root, package the extension with the shared target-based build command:

```bash
php scripts/build.php vscode
code --install-extension dist/doria-language-support.vsix --force
```

Reload VS Code after installation. If the `code` shell command is unavailable, open the Extensions view, choose the `...` menu, select **Install from VSIX...**, and select `dist/doria-language-support.vsix`.

The platform-specific VSIX includes the matching optimized `doria-lsp` executable, so installing the extension enables language-server features without a separate server installation.

## Run a Doria project

Open a project containing `Baton.toml`, open any project file, and use **Run and
Debug** or press `F5`. The generated **Run Doria project** profile finds the
manifest from the active file or workspace and runs:

```bash
baton run
```

Unsaved Doria project files are saved before launch. Program output and input use
VS Code's integrated terminal. Set `release` to `true` for `baton run --release`;
values in `args` are forwarded after `--`.

No `.vscode/launch.json` is required. To keep an explicit profile:

```json
{
  "version": "0.2.0",
  "configurations": [
    {
      "type": "doria",
      "request": "launch",
      "name": "Run Doria project",
      "mode": "project",
      "cwd": "${workspaceFolder}",
      "args": [],
      "release": false,
      "noDebug": true
    }
  ]
}
```

Baton is resolved from `doria.baton.path`, then `DORIA_BATON_PATH`, a
version-matched installed component, then `PATH` (on Windows through `PATHEXT`,
which finds the `baton.cmd` launcher). Changing `doria.baton.path` or
`doria.languageServer.path` restarts the language server. If a Baton project
cannot be loaded, VS Code shows a warning naming the cause.
Standalone source files can use the **Doria: Run standalone file** snippet,
which runs the selected `program` through `doriac run`; that opt-in mode resolves
the compiler from `doria.compiler.path`, `DORIAC_PATH`, Cargo's installed bin
directory, then `PATH`.

These are execution profiles. Source-level breakpoints and stepping will remain
disabled until the Doria toolchain exposes a debugger protocol.

The same Baton override drives language-server project discovery. The extension
watches `Baton.toml`, `Baton.lock`, source creation/deletion, generated output,
and Baton's private inventory, then sends structural notifications to
`doria-lsp` for debounced refresh. Use **Doria: Refresh Project** to request an
immediate refresh. Discovery remains asynchronous; hover and completion never
start Baton.

## Override the bundled language server

For language-server development, build a repository-local server and point the extension at it:

```bash
php scripts/build.php server
export DORIA_LSP_PATH="/absolute/path/to/doria-language-server/target/debug/doria-lsp"
```

The executable is under the repository-level `target/debug/` directory, not under `server/`. Use this mutable build only through an explicit setting or `DORIA_LSP_PATH`; on Windows, its name is `doria-lsp.exe`.

To install the server globally instead:

```bash
php scripts/build.php install-server
doria-lsp --version
```

If `doria-lsp` is on `PATH`, no environment variable is required. GUI-launched VS Code may not inherit shell environment changes until it is restarted. The most deterministic fallback is **Settings → Extensions → Doria → Language Server: Path**, or this workspace setting:

```json
{
  "doria.languageServer.path": "/absolute/path/to/doria-language-server/target/debug/doria-lsp"
}
```

Only existing configured and environment paths are used. Stale paths are ignored so they cannot prevent the bundled server from starting. The extension resolves the server from:

```text
1. doria.languageServer.path
2. DORIA_LSP_PATH
3. doria-lsp bundled in the installed extension
4. Cargo's installed bin directory
5. doria-lsp on PATH
```

The `vscode` build target compiles the optimized server for the host platform, copies it into the extension, and creates a platform-specific VSIX. It then runs the pinned npm install and packaging commands.

After changing the TextMate grammar, reload the VS Code window or restart the Extension Development Host so VS Code reads the updated grammar.

Keep this TextMate grammar aligned with the IntelliJ / JetBrains highlighter under `editors/intellij/doria`. From the repository root, run:

```bash
php scripts/check_editor_highlighting.php
```

Files under `editors/fixtures/` are shared syntax-highlighting smoke fixtures and are excluded from `doria-lsp` diagnostics.

Doria uses distinct spellings for imports and trait composition: file/namespace-scope `use` imports individual, aliased, or grouped names from namespaces, while class-body or trait-body `uses` composes traits. The TextMate grammar keeps these scopes separate as import use and trait-composition uses. It also presents namespace declarations and literal `include` directives; the compiler owns all resolution and diagnostics.

The Quick Fix menu offers `Use import for ...` for compiler-classified fully
qualified names and unresolved short names that match workspace declarations.
The language server shortens qualified occurrences and maintains the file's
`use` declarations. Class-like imports are listed first alphabetically; function
and constant imports follow alphabetically in a separate block. Existing aliases
are reused, ambiguous short names remain explicit choices, and unsafe alias
collisions or comment-interleaved import blocks are left unchanged.
