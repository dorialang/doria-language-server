"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { before, test } = require("node:test");
const { Registry, parseRawGrammar, INITIAL } = require("vscode-textmate");
const { loadWASM, OnigScanner, OnigString } = require("vscode-oniguruma");

let grammar;
before(async () => {
  const wasm = fs.readFileSync(require.resolve("vscode-oniguruma/release/onig.wasm"));
  await loadWASM(wasm.buffer.slice(wasm.byteOffset, wasm.byteOffset + wasm.byteLength));
  const definition = parseRawGrammar(fs.readFileSync(path.join(__dirname, "..", "syntaxes", "doria.tmLanguage.json"), "utf8"), "doria.json");
  grammar = await new Registry({
    onigLib: Promise.resolve({
      createOnigScanner: patterns => new OnigScanner(patterns),
      createOnigString: text => new OnigString(text),
    }),
    loadGrammar: async () => definition,
  }).loadGrammar("source.doria");
});

function tokenize(source) {
  let state = INITIAL;
  return source.split("\n").flatMap(line => {
    const result = grammar.tokenizeLine(line, state);
    state = result.ruleStack;
    return result.tokens.map(token => ({ text: line.slice(token.startIndex, token.endIndex), scopes: token.scopes }));
  });
}

function assertScope(tokens, text, scope) {
  const matches = tokens.filter(token => token.text === text);
  assert.ok(matches.length > 0, `no token ${text}`);
  assert.ok(matches.some(token => token.scopes.includes(scope)), `${text} lacks ${scope}: ${JSON.stringify(matches)}`);
}

test("foreign declarations, unsafe code and calls with type arguments have their own scopes", () => {
  const fixture = fs.readFileSync(path.join(__dirname, "..", "..", "..", "fixtures", "foreign-functions.doria"), "utf8");
  const tokens = tokenize(fixture);
  for (const [text, scope] of [
    ["declare", "keyword.directive.doria"],
    ["unsafe", "variable.parameter.directive.doria"],
    ["unsafe", "keyword.control.unsafe.doria"],
    ["unsafe", "storage.modifier.unsafe.doria"],
    ["\"C\"", "string.quoted.double.abi.doria"],
    ["struct", "keyword.declaration.foreign-type.doria"],
    ["union", "keyword.declaration.foreign-type.doria"],
    ["Color", "entity.name.type.foreign.doria"],
    ["Stream", "entity.name.type.foreign.doria"],
    ["Library", "entity.name.type.attribute.doria"],
    ["@safety", "keyword.other.documentation.tag.doria"],
    ["cast", "entity.name.function.static.doria"],
    ["borrow", "entity.name.function.static.doria"],
    ["ArrayRegion", "support.type.collection.doria"],
    ["function", "storage.type.function.doria"],
    ["use", "keyword.control.import.doria"],
  ]) {
    assertScope(tokens, text, scope);
  }
  assert.ok(tokens.filter(token => token.text === "extern").every(token => token.scopes.includes("keyword.declaration.extern.doria")));
  for (const token of tokens) {
    assert.ok(!token.scopes.some(scope => scope.startsWith("invalid.") || scope.includes("reserved")), token.text);
    assert.ok(token.scopes.length > 1 || /^\s*[\w\\]*\s*$/.test(token.text), `no scope for ${JSON.stringify(token.text)}`);
  }
});

test("struct and union stay ordinary names away from a foreign declaration", () => {
  const tokens = tokenize("let $struct = $value->struct; function union(): void {}");
  assertScope(tokens, "struct", "variable.other.property.doria");
  assertScope(tokens, "union", "entity.name.function.doria");
});

test("a long function type keeps its scopes", () => {
  const tokens = tokenize("function(Dictionary<string, List<int>>, Pointer<Opaque>, Pointer<Opaque>): int32 $compare,");
  assertScope(tokens, "function", "storage.type.function.doria");
  assertScope(tokens, "Dictionary", "support.type.collection.doria");
  assertScope(tokens, "$compare", "variable.other.doria");
});

test("a grouped import may span lines", () => {
  const tokens = tokenize("use Doria\\Std\\Ffi\\{\n    CChar, // The char type\n    CLong as Long,\n};\nclass Color {}");
  assertScope(tokens, "use", "keyword.control.import.doria");
  assertScope(tokens, "Long", "entity.name.type.alias.doria");
  assertScope(tokens, "// The char type", "comment.line.double-slash.doria");
  assertScope(tokens, "class", "keyword.declaration.class.doria");
});
