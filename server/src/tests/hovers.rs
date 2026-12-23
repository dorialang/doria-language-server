use super::*;

const URI: &str = "file:///workspace/program.doria";
const PROGRAM: &str = r#"namespace Acme\Shop;

use Doria\Std\Io\{ReadableStream, ReadOutcome};
use Doria\Std\Io\IoError;

interface Reads { /** Reads one value. */ function read(int $count): int; }

class Reader implements Reads { function read(int $count): int { return $count; } }

class Box<T implements Reads>
{
    function __construct(take T $source) {}
    function next(): int { return $this->source->read(2); }
    function T(): int { return 1; }
}

class Copier<T implements ReadableStream>
{
    function __construct(writable take T $source) {}
    writable function copy(writable Doria\Std\Io\WritableByteRegion $destination): ReadOutcome throws IoError
    {
        return $this->source->read($destination);
    }
}

function first<E>(List<E> $values): E
{
    for (let writable $index = 0; $index < 3; $index++) {
        if ($index == 1) { continue; }
        break;
    }
    return $values[0];
}

function same<K implements Equatable<K>>(K $left, K $right): bool { return $left == $right; }

function run(): void
{
    let $box = new Box<Reader>(new Reader());
    echo $box->next() + $box->T();
    echo Acme\Shop\first<int>([1, 2]);
    echo same(1, 1) ? 1 : 0;
}
"#;

/// The hover for `word` in the first place the program writes `context`.
fn hover(server: &Server, context: &str, word: &str) -> String {
    let start = PROGRAM
        .find(context)
        .unwrap_or_else(|| panic!("no `{context}`"));
    let offset = start + context.find(word).expect("the word is in its context");
    server
        .hover(Some(&params_at(URI, PROGRAM, offset)))
        .and_then(|hover| hover["contents"]["value"].as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("no hover for `{word}` in `{context}`"))
}

#[test]
fn every_part_of_a_program_has_a_hover() {
    let mut server = stage31_server(&["file:///workspace"]);
    open_stage31_document(&mut server, URI, PROGRAM);
    let diagnostics = server.documents[URI].analysis.diagnostics();
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    for (context, word, expected) in [
        ("for (let", "for", "Repeats a statement block."),
        ("continue;", "continue", "starts the next one"),
        ("break;", "break", "Leaves the nearest enclosing loop"),
        (
            "$this->source",
            "$this",
            "The object the method was called on",
        ),
        ("use Doria\\Std\\Io\\{", "Doria", "Namespace `Doria`"),
        ("use Doria\\Std\\Io\\{", "Io", "Namespace `Doria\\Std\\Io`"),
        (
            "use Doria\\Std\\Io\\IoError",
            "Std",
            "Doria\\Std\\Io\\IoError",
        ),
        (
            "Acme\\Shop\\first<int>",
            "Acme",
            "Function `Acme\\Shop\\first`",
        ),
        (
            "Acme\\Shop\\first<int>",
            "Shop",
            "Function `Acme\\Shop\\first`",
        ),
        ("Acme\\Shop\\first<int>", "first", "function first<E>"),
        (
            "writable Doria\\Std\\Io\\WritableByteRegion",
            "Std",
            "WritableByteRegion",
        ),
        ("Box<T implements", "T", "type parameter T implements Reads"),
        ("take T $source", "T", "type parameter T implements Reads"),
        ("->read(2)", "read", "Reads one value."),
        ("->read($destination)", "read", "writable function read("),
        ("first<E>", "E", "type parameter E\n"),
        ("List<E>", "E", "type parameter E\n"),
        ("): E", "E", "type parameter E\n"),
        (
            "Equatable<K>",
            "Equatable",
            "Decides whether two values are equal.",
        ),
        (
            "Equatable<K>",
            "K",
            "type parameter K implements Equatable<K>",
        ),
        ("function T()", "T", "function Box::T(): int"),
    ] {
        let hover = hover(&server, context, word);
        assert!(
            hover.contains(expected),
            "`{word}` in `{context}`:\n{hover}"
        );
    }
}

#[test]
fn a_type_parameter_leads_to_its_declaration() {
    let mut server = stage31_server(&["file:///workspace"]);
    open_stage31_document(&mut server, URI, PROGRAM);
    let declaration = PROGRAM.find("first<E>").unwrap() + "first<".len();
    let used = PROGRAM.find("): E").unwrap() + "): ".len();
    let mut request = params_at(URI, PROGRAM, used);
    assert_eq!(
        server.definition(Some(&request))["range"],
        span_to_range(PROGRAM, Span::new(declaration, declaration + "E".len()))
    );
    request["newName"] = json!("Value");
    assert_eq!(server.rename(Some(&request)), Value::Null);
}

#[test]
fn completion_offers_and_describes_the_core_contracts() {
    let source = "class Version implements Equatable<Version> { function __construct(int $number) {} function equals(Version $other): bool { return $this->number == $other->number; } }\nfunction main(): void { }\n";
    let mut server = stage31_server(&["file:///workspace"]);
    open_stage31_document(&mut server, URI, source);
    let offset = source.find("Version $other").unwrap();
    let completions = server.completion(Some(&params_at(URI, source, offset)));
    for name in [
        "Error",
        "Displayable",
        "Comparable",
        "Equatable",
        "Iterable",
        "Ordering",
    ] {
        let item = completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == name)
            .unwrap_or_else(|| panic!("no `{name}`"));
        assert!(item["documentation"].is_string(), "{item}");
    }
}

#[test]
fn completion_offers_only_directive_keys_in_a_declare() {
    let mut server = stage31_server(&["file:///workspace"]);
    for source in ["declare(", "declare(uns"] {
        open_stage31_document(&mut server, URI, source);
        let completions = server.completion(Some(&params_at(URI, source, source.len())));
        let labels = completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["label"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["unsafe"], "{source}");
    }
}
