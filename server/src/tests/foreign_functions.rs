use std::collections::HashMap;

use super::*;

const PROGRAM: &str = include_str!("../../../editors/fixtures/foreign-functions.doria");
const URI: &str = "file:///workspace/foreign-functions.doria";

fn serve(source: &str) -> Server {
    let mut server = stage31_server(&["file:///workspace"]);
    open_stage31_document(&mut server, URI, source);
    server
}

fn valid(source: &str) -> Server {
    let server = serve(source);
    let diagnostics = server.documents[URI].analysis.diagnostics();
    assert!(diagnostics.is_empty(), "{source}\n{diagnostics:#?}");
    server
}

/// The offset of `word` in the first occurrence of `context`.
fn at(source: &str, context: &str, word: &str) -> usize {
    let start = source
        .find(context)
        .unwrap_or_else(|| panic!("no `{context}`"));
    start + context.find(word).expect("the word is in its context")
}

fn hover(server: &Server, source: &str, context: &str, word: &str) -> String {
    server
        .hover(Some(&params_at(URI, source, at(source, context, word))))
        .and_then(|hover| hover["contents"]["value"].as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("no hover for `{word}` in `{context}`"))
}

/// The items offered after `prefix`, by label.
fn completions(server: &Server, source: &str, prefix: &str) -> HashMap<String, Value> {
    let offset = source
        .find(prefix)
        .unwrap_or_else(|| panic!("no `{prefix}`"))
        + prefix.len();
    server.completion(Some(&params_at(URI, source, offset)))["items"]
        .as_array()
        .expect("completion items")
        .iter()
        .map(|item| (item["label"].as_str().unwrap().to_string(), item.clone()))
        .collect()
}

fn signature(server: &Server, source: &str, prefix: &str) -> Value {
    let offset = at(source, prefix, prefix) + prefix.len();
    server.signature_help(Some(&params_at(URI, source, offset)))["signatures"][0].clone()
}

#[test]
fn the_shared_fixture_has_no_false_diagnostics() {
    assert_eq!(diagnostics_for_document(URI, PROGRAM), Vec::<Value>::new());
    valid(PROGRAM);
}

#[test]
fn hovers_describe_foreign_declarations_and_their_obligations() {
    let server = valid(PROGRAM);
    for (context, word, expected) in [
        (
            "labs(CLong $value)",
            "labs",
            vec![
                "extern \"C\" function labs(CLong $value): CLong",
                "**Safety**\n\nPointers must stay valid",
                "platform C runtime",
                "unsafe context",
            ],
        ),
        (
            "unsafe(labs(",
            "labs",
            vec!["**Safety**\n\nPointers must stay valid"],
        ),
        (
            "openFile(Pointer",
            "openFile",
            vec!["**C Function:** `open`", "`errno`"],
        ),
        (
            "compressBound(",
            "compressBound",
            vec!["native library `zlib`", "The source holds `$length` bytes."],
        ),
        ("compareNumbers(", "compareNumbers", vec!["**C-Callable:**"]),
        (
            "struct Color",
            "Color",
            vec!["uint8[4] $rest;", "Size 6 bytes and alignment 1 byte"],
        ),
        ("struct Color", "struct", vec!["C struct"]),
        (
            "union Number",
            "Number",
            vec!["share its storage", "unsafe context"],
        ),
        ("union Number", "union", vec!["C union"]),
        ("struct Stream", "Stream", vec!["incomplete C type"]),
        (
            "$rest;",
            "$rest",
            vec!["`ArrayRegion<uint8>` of its 4 elements"],
        ),
        ("red: 5", "red", vec!["uint8 $red", "Field of the C struct"]),
        ("$color->green", "green", vec!["uint8 $green"]),
        ("Color::SIZE", "SIZE", vec!["const int SIZE = 6"]),
        (
            "cast<int32>",
            "cast",
            vec!["Pointer<int32>", "unsafe context"],
        ),
        (
            "->read();",
            "read",
            vec!["unsafe function Pointer<int32>::read(): int32"],
        ),
        ("Handle::borrow", "borrow", vec!["Acme\\Native\\Counter"]),
        ("getRegion", "getRegion", vec!["ArrayRegion<int32>"]),
        (
            "ArrayRegion<int32>",
            "ArrayRegion",
            vec!["Readonly borrowed view"],
        ),
        (
            "Pointer<CChar> $path",
            "Pointer",
            vec!["`const T *` in C", "`?Pointer<T>`"],
        ),
        ("CLong $value", "CLong", vec!["32 bits on Windows"]),
        (
            "CString::from",
            "from",
            vec!["Panics when the string contains NUL"],
        ),
        ("$path->pointer", "pointer", vec!["Pointer<CChar> $pointer"]),
        (
            "lastSystemCode",
            "lastSystemCode",
            vec!["last foreign call"],
        ),
        (
            "#[NonBlocking]",
            "NonBlocking",
            vec![
                "Target: foreign function `Acme\\Native\\labs`",
                "property hooks may call it",
            ],
        ),
        ("#[Library", "Library", vec!["`extern \"C\"` block"]),
        ("declare(unsafe", "unsafe", vec!["policy for unsafe code"]),
        (
            "    unsafe {",
            "unsafe",
            vec!["`unsafe { ... }` is a block"],
        ),
        ("extern \"C\" {", "extern", vec!["C"]),
    ] {
        let hover = hover(&server, PROGRAM, context, word);
        for expected in expected {
            assert!(
                hover.contains(expected),
                "`{word}` in `{context}` lacks `{expected}`:\n{hover}"
            );
        }
        for outdated in [
            "not supported",
            "cannot be built",
            "planned",
            "Planned",
            "PHP output",
        ] {
            assert!(
                !hover.contains(outdated),
                "`{word}` in `{context}`:\n{hover}"
            );
        }
    }
}

#[test]
fn a_hover_says_each_thing_once() {
    let server = valid(PROGRAM);
    let method = hover(&server, PROGRAM, "Counter::readColor", "readColor");
    for once in [
        "Reads a color.",
        "The pointer addresses one color.",
        "**Source Dispatch:**",
        "```doria",
    ] {
        assert_eq!(method.matches(once).count(), 1, "`{once}`:\n{method}");
    }
}

#[test]
fn help_is_the_same_inside_and_outside_a_namespace() {
    let global = PROGRAM.replace("namespace Acme\\Native;\n", "");
    let inside = valid(PROGRAM);
    let outside = valid(&global);
    for (context, word) in [
        ("unsafe(labs(", "labs"),
        ("cast<int32>", "cast"),
        ("Handle::create", "create"),
        ("$counter->calls", "calls"),
        ("$number->whole", "whole"),
        ("Platform::operatingSystem", "operatingSystem"),
    ] {
        assert_eq!(
            hover(&inside, PROGRAM, context, word).replace("Acme\\Native\\", ""),
            hover(&outside, &global, context, word),
            "`{word}` in `{context}`"
        );
    }
}

#[test]
fn completion_offers_members_with_their_types_and_obligations() {
    let source = r#"use Doria\Std\Ffi\{CString, Handle, OperatingSystem, Platform, Pointer, WritablePointer};
extern "C" struct Point { int32 $x; int32 $y; }
/** @safety The point outlives the call. */
extern "C" { function scale(WritablePointer<Point> $point, int32 $factor): void; }
class Holder
{
    /**
     * Frees the block.
     *
     * @safety Nothing else frees it.
     */
    static unsafe function release(int $id): void {}
}
function use(Pointer<Point> $pointer, Point $point, int32[] $numbers): void
{
    let $region = $numbers->getRegion(0, 1);
    unsafe {
        $pointer->read();
        echo $point->x;
        echo $region->length;
        Holder::release(1);
        Pointer::to($point);
        echo Point::SIZE;
        scale(WritablePointer::fromAddress(1), 2);
    }
}
"#;
    let server = serve(source);
    let pointer = completions(&server, source, "$pointer->");
    assert!(
        pointer["read"]["detail"]
            .as_str()
            .unwrap()
            .contains("Point"),
        "{:?}",
        pointer["read"]
    );
    assert!(
        pointer.contains_key("offset") && pointer.contains_key("address"),
        "{pointer:?}"
    );
    let point = completions(&server, source, "echo $point->");
    assert_eq!(point["x"]["detail"], "int32 $x");
    let region = completions(&server, source, "$region->");
    assert!(
        region.contains_key("length") && region.contains_key("pointer"),
        "{region:?}"
    );
    let companion = completions(&server, source, "        Pointer::");
    assert!(
        companion.contains_key("cast") && companion.contains_key("to"),
        "{companion:?}"
    );
    let constants = completions(&server, source, "echo Point::");
    assert!(
        constants.contains_key("SIZE") && constants.contains_key("ALIGNMENT"),
        "{constants:?}"
    );
    let release = completions(&server, source, "Holder::");
    assert!(
        release["release"]["documentation"]
            .as_str()
            .unwrap()
            .contains("Nothing else frees it."),
        "{:?}",
        release["release"]
    );
    let names = completions(&server, source, "        sc");
    assert!(
        names["scale"]["documentation"]
            .as_str()
            .unwrap()
            .contains("The point outlives the call."),
        "{:?}",
        names["scale"]
    );
}

#[test]
fn every_type_the_compiler_provides_is_documented() {
    for name in crate::compiler_known_types::names() {
        assert!(
            crate::compiler_known_types::documentation(&name).is_some_and(|text| !text.is_empty()),
            "`{name}` has no documentation"
        );
    }
    for name in BUILT_IN_TYPES {
        if doriac::lexer::keyword_kind(name).is_none() {
            assert!(
                !type_completion_item(name)["documentation"].is_null(),
                "`{name}`"
            );
        }
    }
    let labels = completion_labels();
    for name in ["ArrayRegion", "WritableArrayRegion"] {
        assert!(labels.iter().any(|label| label == name), "`{name}`");
    }
}

#[test]
fn signature_help_shows_what_the_caller_must_ensure() {
    let server = valid(PROGRAM);
    let open = signature(&server, PROGRAM, "openFile($path->pointer, ");
    assert_eq!(open["activeParameter"], 1);
    assert_eq!(open["documentation"]["kind"], "markdown");
    assert!(open["documentation"]["value"]
        .as_str()
        .unwrap()
        .contains("Pointers must stay valid"));
    let color = signature(&server, PROGRAM, "new Color(");
    let label = color["label"].as_str().unwrap();
    assert!(
        label.contains("uint8 $green = ...") && label.contains("ArrayRegion<uint8> $rest"),
        "{label}"
    );
    let borrow = signature(&server, PROGRAM, "Handle::borrow<Counter>(");
    assert!(
        borrow["label"].as_str().unwrap().contains("$handle"),
        "{borrow}"
    );
}

#[test]
fn a_foreign_field_renames_with_its_named_arguments_across_files() {
    let native_uri = "file:///workspace/native.doria";
    let app_uri = "file:///workspace/app.doria";
    let native = "namespace Acme;\nextern \"C\" struct Color { uint8 $red; }\n";
    let app = "namespace Acme;\nfunction paint(): void { let writable $color = new Color(red: 5); $color->red = 6; echo $color->red; }\n";
    let mut server = stage31_server(&["file:///workspace"]);
    open_stage31_document(&mut server, native_uri, native);
    open_stage31_document(&mut server, app_uri, app);
    let diagnostics = server.documents[app_uri].analysis.diagnostics();
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    for (uri, source, offset) in [
        (native_uri, native, native.find("$red").unwrap()),
        (app_uri, app, app.find("red: 5").unwrap()),
        (app_uri, app, app.rfind("red;").unwrap()),
    ] {
        let mut request = params_at(uri, source, offset);
        let definition = server.definition(Some(&request));
        assert_eq!(definition["uri"], native_uri);
        request["context"] = json!({ "includeDeclaration": true });
        assert_eq!(
            server.references(Some(&request)).as_array().unwrap().len(),
            4
        );
        request["newName"] = json!("crimson");
        let rename = server.rename(Some(&request));
        let texts = |uri: &str| {
            rename["changes"][uri]
                .as_array()
                .expect("edits")
                .iter()
                .map(|edit| edit["newText"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(native_uri), ["$crimson"]);
        assert_eq!(texts(app_uri), ["crimson"; 3]);
    }
}

#[test]
fn a_member_the_compiler_provides_is_not_renamed() {
    let server = valid(PROGRAM);
    for (context, word) in [
        ("cast<int32>", "cast"),
        ("$path->pointer", "pointer"),
        ("getRegion", "getRegion"),
        ("Color::SIZE", "SIZE"),
    ] {
        let mut request = params_at(URI, PROGRAM, at(PROGRAM, context, word));
        request["newName"] = json!("renamed");
        assert_eq!(server.rename(Some(&request)), Value::Null, "{context}");
    }
}

#[test]
fn documentation_templates_ask_for_the_safety_of_unsafe_functions() {
    for (declaration, expected) in [
        (
            "unsafe function write(int $address): void {}",
            " * @param int $address\n * @return void\n * @safety\n */",
        ),
        (
            "extern \"C\" { function close(int32 $file): int32; }",
            " *\n * @safety\n */",
        ),
        (
            "extern \"C\" struct Point\n{\n    int32 $x;\n}",
            "/**\n * \n */",
        ),
        (
            "function add(int $value): int { return $value; }",
            " * @return int\n */",
        ),
    ] {
        let source = format!("/**\n{declaration}\n");
        let edits = documentation_comment_edits(&source, 3);
        assert!(
            edits[0].new_text.ends_with(expected),
            "{declaration}: {:?}",
            edits[0].new_text
        );
    }
    let field = "extern \"C\" struct Point\n{\n    /**\n    int32 $x;\n}\n";
    let edits = documentation_comment_edits(field, field.find("/**").unwrap() + 3);
    assert!(
        edits[0].new_text.contains("@var int32"),
        "{:?}",
        edits[0].new_text
    );
}

#[test]
fn diagnostics_follow_the_policy_for_unsafe_code() {
    let source = "function main(): void { unsafe { echo 1; } }\n";
    let codes = |policy: UnsafePolicy, source: &str| {
        let context = CompilationContext {
            unsafe_policy: policy,
            ..CompilationContext::standalone(URI)
        };
        Document::with_context(URI, source.to_string(), Some(1), context)
            .analysis
            .diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>()
    };
    let allowed = codes(UnsafePolicy::Allow, source);
    assert!(!allowed.contains(&"E0815"), "{allowed:?}");
    let denied = codes(UnsafePolicy::Deny, source);
    assert!(denied.contains(&"E0815"), "{denied:?}");
    let file = codes(
        UnsafePolicy::Allow,
        &format!("declare(unsafe: \"deny\");\n{source}"),
    );
    assert!(file.contains(&"E0815"), "{file:?}");
}

#[test]
fn semantic_tokens_cover_foreign_declarations() {
    let server = valid(PROGRAM);
    let tokens = server.documents[URI].analysis.semantic_token_spans();
    let legend = initialize_result()["capabilities"]["semanticTokensProvider"]["legend"]
        ["tokenTypes"]
        .clone();
    for (context, word, expected) in [
        ("struct Color", "Color", "type"),
        ("struct Color", "struct", "keyword"),
        ("$rest;", "$rest", "variable"),
        ("labs(CLong $value)", "labs", "function"),
        ("cast<int32>", "cast", "function"),
        ("Handle::borrow", "borrow", "function"),
        ("red: 5", "red", "variable"),
        ("OperatingSystem::Windows", "Windows", "enumMember"),
    ] {
        let start = at(PROGRAM, context, word);
        let (_, kind, _) = tokens
            .iter()
            .find(|(span, _, _)| span.start == start && span.end == start + word.len())
            .unwrap_or_else(|| panic!("no token for `{word}` in `{context}`"));
        assert_eq!(legend[*kind as usize], expected, "`{word}` in `{context}`");
    }
}

#[test]
fn array_regions_of_every_element_type_follow_the_compiler() {
    let copy = "{ let writable $view = $to->getWritableRegion(0, 1); return $view->copyFrom($from->getRegion(0, 1)); }";
    let source = format!(
        r#"class Leaf {{ function __construct(int $id) {{}} }}
class Seed implements Cloneable {{
    function __construct(int $id) {{}}
    function clone(): self {{ return new Seed($this->id); }}
}}
function seeds(writable Seed[] $to, Seed[] $from): int {copy}
function words(writable string[] $to, string[] $from): int {copy}
function present((?int)[] $maybe): int {{ ?int $value = $maybe[0]; return $value ?? 0; }}
"#
    );
    let server = valid(&source);
    let text = hover(&server, &source, "$view->copyFrom", "copyFrom");
    assert!(text.contains("ArrayRegion<Seed>"), "{text}");

    for (extra, code) in [
        (
            format!("function leaves(writable Leaf[] $to, Leaf[] $from): int {copy}"),
            "E0528",
        ),
        (
            format!("function open<T>(writable T[] $to, T[] $from): int {copy}"),
            "E0528",
        ),
        (
            "function first((?int)[] $maybe): int { ?int $value = $maybe[0]; int $n = $value; return $n; }"
                .to_string(),
            "E0403",
        ),
    ] {
        let server = serve(&format!("{source}{extra}\n"));
        let codes = server.documents[URI]
            .analysis
            .diagnostics()
            .iter()
            .map(|diagnostic| diagnostic.code.to_string())
            .collect::<Vec<_>>();
        assert_eq!(codes, [code], "{extra}");
    }
}
