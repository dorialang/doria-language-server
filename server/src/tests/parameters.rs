use super::*;

const LIBRARY: &str = "file:///workspace/library.doria";
const PROGRAM: &str = "file:///workspace/program.doria";

fn serve(library: &str, program: &str) -> Server {
    let mut server = stage31_server(&["file:///workspace"]);
    open_stage31_document(&mut server, LIBRARY, library);
    open_stage31_document(&mut server, PROGRAM, program);
    for uri in [LIBRARY, PROGRAM] {
        let diagnostics = server.documents[uri].analysis.diagnostics();
        assert!(diagnostics.is_empty(), "{uri}\n{diagnostics:#?}");
    }
    server
}

fn apply(source: &str, edits: &Value) -> String {
    let mut edits = edits
        .as_array()
        .into_iter()
        .flatten()
        .map(|edit| {
            let offset = |end: &str| {
                let position = &edit["range"][end];
                let place = |name: &str| position[name].as_u64().unwrap() as u32;
                position_to_byte_offset(source, place("line"), place("character"))
            };
            (
                offset("start")..offset("end"),
                edit["newText"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    edits.sort_by_key(|(range, _)| range.start);
    let mut text = source.to_string();
    for (range, replacement) in edits.into_iter().rev() {
        text.replace_range(range, replacement);
    }
    text
}

/// Every place either file writes `title`, as the program's one name for it.
fn places<'a>(library: &'a str, program: &'a str) -> Vec<(&'static str, &'a str, usize)> {
    [(LIBRARY, library), (PROGRAM, program)]
        .into_iter()
        .flat_map(|(uri, source)| {
            source
                .match_indices("title")
                .map(move |(offset, _)| (uri, source, offset))
        })
        .collect()
}

/// Renaming `title` where any file names it renames it everywhere, and every
/// place leads to the same references and the same declarations.
fn assert_one_name(library: &str, program: &str) {
    let server = serve(library, program);
    let places = places(library, program);
    for (uri, source, offset) in &places {
        let mut request = params_at(uri, source, *offset);
        request["newName"] = json!("headline");
        let rename = server.rename(Some(&request));
        for (uri, source) in [(LIBRARY, library), (PROGRAM, program)] {
            assert_eq!(
                apply(source, &rename["changes"][uri]),
                source.replace("title", "headline"),
                "from {offset} in {source}"
            );
        }
        request["context"] = json!({ "includeDeclaration": true });
        assert_eq!(
            server.references(Some(&request)).as_array().unwrap().len(),
            places.len(),
            "from {offset} in {source}"
        );
        assert!(!server.definition(Some(&request)).is_null());
    }
}

#[test]
fn a_function_parameter_renames_with_its_named_arguments_in_other_files() {
    assert_one_name(
        "namespace Acme;\nfunction show(string $title, int $size = 1): void { echo $title; }\n",
        "namespace Acme;\nfunction run(): void { show(size: 2, title: \"Doria\"); show(\"Again\"); show(title: \"Once more\"); }\n",
    );
}

#[test]
fn a_method_parameter_renames_with_its_named_arguments_in_other_files() {
    assert_one_name(
        "namespace Acme;\nclass Page { function show(string $title): void { echo $title; } static function print(string $text): void { echo $text; } }\n",
        "namespace Acme;\nfunction run(): void { let $page = new Page(); $page->show(title: \"Doria\"); Page::print(text: \"Other\"); }\n",
    );
}

#[test]
fn a_promoted_parameter_and_its_property_rename_together_from_anywhere() {
    assert_one_name(
        "namespace Acme;\nclass Article { function __construct(string $title) { echo $title; echo $this->title; } function show(): void { echo $this->title; } }\n",
        "namespace Acme;\nfunction run(): void { let $article = new Article(title: \"Doria\"); echo $article->title; $article->show(); }\n",
    );
}

#[test]
fn a_promoted_parameter_renames_in_a_project_with_traits() {
    assert_one_name(
        "namespace Acme;\ntrait Marks { function mark(): string { return \"*\"; } }\nclass Article { uses Marks; function __construct(string $title) { echo $title; echo $this->title; } }\n",
        "namespace Acme;\nfunction run(): void { let $article = new Article(title: \"Doria\"); echo $article->title; echo $article->mark(); }\n",
    );
}

#[test]
fn methods_of_one_family_rename_their_shared_parameter_together() {
    assert_one_name(
        "namespace Acme;\ninterface Shows { function show(string $title): void; }\nopen class Page implements Shows { open function show(string $title): void { echo $title; } }\n",
        "namespace Acme;\nclass Cover extends Page { override function show(string $title): void { parent::show(title: $title); } }\nfunction present(Shows $page): void { $page->show(title: \"Doria\"); }\nfunction run(): void { present(new Cover()); new Page()->show(title: \"Page\"); }\n",
    );
}

#[test]
fn a_trait_parameter_renames_with_the_calls_of_the_classes_that_use_it() {
    assert_one_name(
        "namespace Acme;\ntrait Shows { function show(string $title): void { echo $title; } }\nclass Page { uses Shows; }\n",
        "namespace Acme;\nclass Cover { uses Shows; }\nfunction run(): void { new Page()->show(title: \"Page\"); new Cover()->show(title: \"Cover\"); }\n",
    );
}

#[test]
fn a_call_inside_a_string_renames_by_its_name() {
    assert_one_name(
        "namespace Acme;\nfunction title(string $text): string { return $text; }\nclass Page { static function show(): string { return \"{title(\"Doria\")}\"; } }\n",
        "namespace Acme;\nfunction run(): void { echo \"{title(\"a\")} and {Acme\\title(title(\"b\"))}\"; echo \"{Page::show()}\"; }\n",
    );
}

#[test]
fn a_captured_variable_renames_inside_the_closures_that_use_it() {
    assert_one_name(
        "namespace Acme;\nclass Page { string $name = \"Doria\"; }\n",
        "namespace Acme;\nfunction run(): void { let $title = new Page(); let $short = fn() with ($title) => $title->name; let $long = function(): string with ($title) { let $inner = fn() with ($title) => $title->name; return $inner() . $title->name; }; echo $short(); echo $long(); echo $title->name; }\n",
    );
    assert_one_name(
        "namespace Acme;\nclass Page { string $name = \"Doria\"; }\n",
        "namespace Acme;\nfunction run(): void { let $title = new Page(); let $own = fn() with (take $title) => $title->name; echo $own(); }\n",
    );
}

#[test]
fn a_closure_parameter_renames_only_in_its_closure() {
    let program = "namespace Acme;\nfunction run(): void { let $title = 1; let $add = fn(int $value) => $value + 1; let $both = function(int $value): int with ($title) { return $value + $title; }; echo $add($title) + $both(2); }\n";
    let server = serve("namespace Acme;\nclass Page {}\n", program);
    let mut request = params_at(PROGRAM, program, program.find("$value").unwrap());
    request["newName"] = json!("$count");
    let rename = server.rename(Some(&request));
    assert_eq!(
        apply(program, &rename["changes"][PROGRAM]),
        program.replacen("$value", "$count", 2)
    );
}

#[test]
fn a_loop_binding_renames_in_its_loop() {
    assert_one_name(
        "namespace Acme;\nfunction show(string $text): void { echo $text; }\n",
        "namespace Acme;\nfunction run(): void { List<string> $all = [\"a\"]; foreach ($all as string $title) { show($title); let $later = fn() with ($title) => $title; echo $later(); } }\n",
    );
}

#[test]
fn a_property_renames_where_it_is_written_and_called() {
    assert_one_name(
        "namespace Acme;\nclass Page { writable int $title = 1 { get => $this->title; set(int $next) { $this->title = $next; } } }\n",
        "namespace Acme;\nfunction run(): void { let writable $page = new Page(); $page->title = 3; $page->title += 1; echo $page->title; }\n",
    );
    assert_one_name(
        "namespace Acme;\nclass Page { function(int): int $title = fn(int $value) => $value * 2; function run(): int { return $this->title(2); } }\n",
        "namespace Acme;\nfunction run(): void { echo new Page()->run(); }\n",
    );
}

#[test]
fn a_payload_field_renames_with_its_named_arguments() {
    assert_one_name(
        "namespace Acme;\nenum Heading { case None; case Text(int $size, string $title); }\n",
        "namespace Acme;\nfunction run(): void { let $heading = Heading::Text(title: \"Doria\", size: 1); echo match ($heading) { Heading::None => \"\", Heading::Text($size, $text) => $text }; }\n",
    );
}

#[test]
fn names_in_default_values_and_trait_constants_rename() {
    let library = "namespace Acme;\nenum Heading { case Empty; case Text(string $text); }\nfunction plain(): string { return \"Doria\"; }\ntrait Marks { const Heading FIRST = Heading::Empty; }\n";
    let program = "namespace Acme;\nclass Page { uses Marks; function __construct(Heading $heading = Heading::Empty) { let $other = function(Heading $inner): Heading { return Heading::Empty; }; $other($heading); } function show(Heading $heading = Heading::Empty): void {} }\nfunction run(Heading $heading = Heading::Empty): void { new Page()->show(); }\n";
    let server = serve(library, program);
    let mut request = params_at(LIBRARY, library, library.find("Empty").unwrap());
    request["newName"] = json!("Blank");
    let rename = server.rename(Some(&request));
    let library = apply(library, &rename["changes"][LIBRARY]);
    let program = apply(program, &rename["changes"][PROGRAM]);
    assert!(
        !library.contains("Empty") && !program.contains("Empty"),
        "{library}{program}"
    );
    serve(&library, &program);
}

#[test]
fn names_that_the_language_or_a_relation_fixes_are_not_renamed() {
    let library = "namespace Acme;\nclass Failure implements Error { function __construct(string $message) {} function __destruct() {} }\nopen class Base { open int $size = 1 { get => $this->size; } function __construct(string $label) {} }\ninterface Counts { int $count { get; } }\nclass Tally implements Counts { int $count { get => 3; } }\nopen class Total { int $count { get => 1; } }\nclass Sum extends Total implements Counts {}\n";
    let program = "namespace Acme;\nclass Child extends Base { override int $size = 2 { get => $this->size; } function __construct(override string $label) { parent::__construct($label); } }\nfunction run(): void { let $failure = new Failure(\"no\"); echo $failure->message; let $child = new Child(\"a\"); echo $child->size; echo $child->label; echo new Tally()->count; echo new Sum()->count; }\n";
    let server = serve(library, program);
    for name in [
        "__construct",
        "__destruct",
        "message",
        "size",
        "label",
        "count",
    ] {
        for (uri, source) in [(LIBRARY, library), (PROGRAM, program)] {
            for (offset, _) in source.match_indices(name) {
                let mut request = params_at(uri, source, offset);
                request["newName"] = json!("other");
                assert_eq!(
                    server.rename(Some(&request)),
                    Value::Null,
                    "{name} at {offset} in {uri}"
                );
            }
        }
    }
}

#[test]
fn a_parameter_the_compiler_names_is_not_renamed() {
    let library = "namespace Acme;\nclass Version implements Equatable<Version> { function __construct(int $number) {} function equals(Version $other): bool { return $this->number == $other->number; } }\n";
    let program =
        "namespace Acme;\nfunction run(): void { echo new Version(1)->equals(other: new Version(2)) ? 1 : 0; }\n";
    let server = serve(library, program);
    let mut request = params_at(LIBRARY, library, library.find("$other").unwrap());
    request["newName"] = json!("second");
    assert_eq!(server.rename(Some(&request)), Value::Null);
}

#[test]
fn a_renamed_foreign_function_keeps_the_symbol_it_binds() {
    let program =
        "namespace Acme;\nfunction run(): void { unsafe { echo abs(Int32::from(-4)); } }\n";
    let renamed = program.replace("abs", "magnitude");
    for (library, expected) in [
        (
            "namespace Acme;\nextern \"C\" { /** @safety None. */ function abs(int32 $value): int32; }\n",
            "namespace Acme;\nextern \"C\" { /** @safety None. */ #[Doria\\Std\\Ffi\\LinkName(\"abs\")] function magnitude(int32 $value): int32; }\n",
        ),
        (
            "namespace Acme;\nuse Doria\\Std\\Ffi\\LinkName;\nextern \"C\" { /** @safety None. */ #[LinkName(\"labs\")] function other(int64 $value): int64; /** @safety None. */ function abs(int32 $value): int32; }\n",
            "namespace Acme;\nuse Doria\\Std\\Ffi\\LinkName;\nextern \"C\" { /** @safety None. */ #[LinkName(\"labs\")] function other(int64 $value): int64; /** @safety None. */ #[LinkName(\"abs\")] function magnitude(int32 $value): int32; }\n",
        ),
        (
            "namespace Acme;\nextern \"C\" { /** @safety None. */ #[Doria\\Std\\Ffi\\LinkName(\"labs\")] function abs(int32 $value): int32; }\n",
            "namespace Acme;\nextern \"C\" { /** @safety None. */ #[Doria\\Std\\Ffi\\LinkName(\"labs\")] function magnitude(int32 $value): int32; }\n",
        ),
    ] {
        let server = serve(library, program);
        let mut request = params_at(PROGRAM, program, program.find("abs").unwrap());
        request["newName"] = json!("magnitude");
        let rename = server.rename(Some(&request));
        assert_eq!(apply(library, &rename["changes"][LIBRARY]), expected);
        assert_eq!(apply(program, &rename["changes"][PROGRAM]), renamed);
        serve(expected, &renamed);
    }
}
