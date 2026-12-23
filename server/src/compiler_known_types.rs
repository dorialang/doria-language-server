//! What the editor shows for the types of the standard library that the
//! compiler knows without an authored declaration.
//!
//! The compiler owns the names, the declarations and the text of the
//! declarations. This module reads them for hovers and completion and adds
//! the prose the compiler has none of.

use std::collections::HashMap;
use std::sync::LazyLock;

use doriac::ast::{
    ClassDecl, ClassMember, FunctionDecl, Item, MemberAccess, Program, PropertyDecl,
};
use doriac::names::{Edition, GlobalSymbolKind};
use doriac::source::Span;
use doriac::{compiler_known, compiler_known_ffi as ffi, foreign};

use crate::analysis;

/// The canonical name of every such type, in the compiler's order.
pub(crate) fn names() -> impl Iterator<Item = String> {
    doriac::names::compiler_known_symbol_facts(Edition::Doria2026)
        .into_iter()
        .filter(|fact| {
            fact.kind == GlobalSymbolKind::CompilerKnownType && fact.source_name.contains('\\')
        })
        .map(|fact| fact.source_name)
}

/// The core contracts, which every program names without an import, and what
/// they are declared with.
pub(crate) fn contracts() -> impl Iterator<Item = &'static str> {
    contract_declarations().filter_map(item_name)
}

fn contract_declarations() -> impl Iterator<Item = &'static Item> {
    doriac::compiler_known_contracts::declarations()
        .items
        .iter()
}

/// What a hover or a completion says about the core contract `name`.
pub(crate) fn contract_documentation(name: &str) -> Option<String> {
    let declaration = contract_declarations().find(|item| item_name(item) == Some(name))?;
    let prose = contract_prose(name)?;
    // `Error` declares nothing here: its text states what the compiler checks.
    if name == "Error" {
        return Some(prose.to_string());
    }
    let surface = declaration_surface(declaration)?;
    Some(format!("```doria\n{surface}\n```\n\n{prose}"))
}

pub(crate) fn contract_prose(name: &str) -> Option<&'static str> {
    Some(match name {
        "Displayable" | "Error" => return crate::core_type_description(name),
        "Comparable" => "Orders the values of a type. Keys of a `SortedDictionary` and elements of a `SortedSet` or a `PriorityQueue` require it.",
        "Equatable" => "Decides whether two values are equal.",
        "Hashable" => "Gives a value the hash it is found by. Keys of a `Dictionary` and elements of a `Set` require it. Values that are equal must have the same hash.",
        "Cloneable" => "Makes a separate, owned copy of a value.",
        "Iterable" => "Lets `foreach` walk a value. Each loop asks for a new `Iterator<T>`.",
        "Iterator" => "A position in a sequence of values. `hasCurrent` reports whether there is a value at the position, `getCurrent` reads it, and `advance` moves to the next one.",
        "Ordering" => "The result of `compare`: where the first value stands beside the second.",
        _ => return None,
    })
}

/// The LSP completion kind of the type `name`.
pub(crate) fn completion_kind(name: &str) -> u32 {
    if doriac::inline_value::InlineValueKind::for_name(name).is_some() {
        return 22;
    }
    let declaration = declaration(name)
        .or_else(|| contract_declarations().find(|item| item_name(item) == Some(name)));
    match declaration {
        Some(Item::Enum(_)) => 13,
        Some(Item::Interface(_)) => 8,
        Some(Item::Class(_)) => 7,
        _ => 25,
    }
}

/// Whether `new` builds the type `name`; `None` when the compiler declares no
/// such class.
pub(crate) fn is_constructible(name: &str) -> Option<bool> {
    let Some(Item::Class(class)) = declaration(name) else {
        return None;
    };
    // Only the test runtime builds the assertion error, which has no source.
    Some(
        source_text(class.span).is_some()
            && !class.members.iter().any(|member| {
                matches!(member, ClassMember::Method(method)
            if method.name == "__construct" && method.access == MemberAccess::Internal)
            }),
    )
}

/// What a hover or a completion says about the type `name`.
pub(crate) fn documentation(name: &str) -> Option<String> {
    if let Some(ty) = doriac::inline_value::InlineValueKind::for_name(name) {
        return Some(analysis::inline_value_documentation(ty));
    }
    if let Some(ty) = doriac::byte_intrinsics::type_from_source_name(name) {
        return doriac::byte_intrinsics::type_documentation(&ty).map(str::to_string);
    }
    if let Some(member) = analysis::compiler_test_member_hover(name) {
        return Some(member.to_string());
    }
    let surface = declaration(name).and_then(declaration_surface);
    let prose = prose(name);
    if surface.is_none() && prose.is_empty() {
        return crate::core_type_description(name).map(str::to_string);
    }
    Some(
        surface
            .map(|surface| format!("```doria\n{surface}\n```"))
            .into_iter()
            .chain(prose.into_iter().map(str::to_string))
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

fn declaration(name: &str) -> Option<&'static Item> {
    static DECLARATIONS: LazyLock<HashMap<String, Item>> = LazyLock::new(|| {
        let empty = doriac::parse_source("<compiler-known>", "").expect("an empty source parses");
        let augment: [fn(&Program) -> Program; 8] = [
            doriac::compiler_known_io::augment_program,
            doriac::compiler_known_stream::augment_program,
            doriac::compiler_known_time::augment_program,
            doriac::compiler_known_concurrency::augment_program,
            doriac::compiler_known_term::augment_program,
            doriac::compiler_known_test::augment_program,
            doriac::compiler_known_text::augment_program,
            ffi::augment_program,
        ];
        augment
            .into_iter()
            .flat_map(|augment| augment(&empty).items)
            .filter_map(|item| Some((item_name(&item)?.to_string(), item)))
            .collect()
    });
    DECLARATIONS.get(name)
}

fn item_name(item: &Item) -> Option<&str> {
    match item {
        Item::Class(declaration) => Some(&declaration.name),
        Item::Enum(declaration) => Some(&declaration.name),
        Item::Interface(declaration) => Some(&declaration.name),
        _ => None,
    }
}

/// The declaration as a program can use it: no internal member, no body.
fn declaration_surface(item: &Item) -> Option<String> {
    match item {
        Item::Class(declaration) => class_surface(declaration),
        Item::Interface(declaration) => source_text(declaration.span).map(str::to_string),
        Item::Enum(declaration) => {
            source_text(declaration.span)
                .map(str::to_string)
                .or_else(|| {
                    let cases = declaration
                        .cases
                        .iter()
                        .map(|case| {
                            let payload = case
                                .payload
                                .iter()
                                .map(|field| format!("{} ${}", field.ty, field.name))
                                .collect::<Vec<_>>();
                            let payload = if payload.is_empty() {
                                String::new()
                            } else {
                                format!("({})", payload.join(", "))
                            };
                            format!("    case {}{payload};", case.name)
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    Some(format!("enum {} {{\n{cases}\n}}", declaration.name))
                })
        }
        _ => None,
    }
}

fn class_surface(declaration: &ClassDecl) -> Option<String> {
    let source = source_text(declaration.span)?;
    let head = source[..source.find('{')?].trim_end();
    let members = declaration
        .members
        .iter()
        .filter_map(|member| match member {
            ClassMember::Method(method) => method_surface(method),
            ClassMember::Property(property) => property_surface(property),
            ClassMember::Constant(constant) if constant.access == MemberAccess::External => {
                source_text(constant.span).map(str::to_string)
            }
            ClassMember::Constant(_) | ClassMember::Uses(_) => None,
        })
        .map(|member| format!("    {member}\n"))
        .collect::<String>();
    Some(if members.is_empty() {
        format!("{head} {{}}")
    } else {
        format!("{head} {{\n{members}}}")
    })
}

fn method_surface(method: &FunctionDecl) -> Option<String> {
    if method.access == MemberAccess::Internal || method.name == "__destruct" {
        return None;
    }
    Some(format!(
        "{};",
        text_before(method.span, method.body.span())?
    ))
}

fn property_surface(property: &PropertyDecl) -> Option<String> {
    if property.access == MemberAccess::Internal {
        return None;
    }
    let source = source_text(property.span)?;
    let head = &source[..property.name_span.end.checked_sub(property.span.start)?];
    let head = if property.is_static && !head.starts_with("static ") {
        format!("static {head}")
    } else {
        head.to_string()
    };
    if property.hooks.is_empty() {
        return Some(format!("{head};"));
    }
    let hooks = property
        .hooks
        .iter()
        .map(|hook| Some(format!("{};", text_before(hook.span, hook.body.span())?)))
        .collect::<Option<Vec<_>>>()?
        .join(" ");
    Some(format!("{head} {{ {hooks} }}"))
}

/// The text of `whole` up to where `end` starts.
fn text_before(whole: Span, end: Span) -> Option<&'static str> {
    let source = source_text(whole)?;
    source
        .get(..end.start.checked_sub(whole.start)?)
        .map(str::trim_end)
}

/// The compiler's text at `span`, when the declaration there has one.
fn source_text(span: Span) -> Option<&'static str> {
    let text = if span.source == doriac::compiler_known_contracts::SOURCE_ID {
        doriac::compiler_known_contracts::SOURCE_TEXT
    } else {
        compiler_known::source(span.source)?.text()
    };
    text.get(span.start..span.end)
        .filter(|text| !text.is_empty())
}

/// What applying the compiler's attribute `name` does.
pub(crate) fn attribute_effect(name: &str) -> Option<&'static str> {
    match name {
        "Test" => Some("Marks a function as a test, which `baton test` runs."),
        _ => foreign_type_documentation(name),
    }
}

/// What the declaration does not say.
fn prose(name: &str) -> Vec<&'static str> {
    [
        analysis::pending_request_documentation(name),
        analysis::transfer_result_documentation(name),
        analysis::file_position_documentation(name),
        analysis::writable_file_documentation(name),
        module_type_documentation(name),
        foreign_type_documentation(name),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn module_type_documentation(name: &str) -> Option<&'static str> {
    Some(match name {
        doriac::compiler_known_stream::STANDARD_STREAMS => analysis::STANDARD_STREAM_DOCUMENTATION,
        doriac::compiler_known_stream::TRANSFER_GROUP => analysis::TRANSFER_GROUP_CONTROL_DOCUMENTATION,
        doriac::compiler_known_io::IO_OPERATION => "Compiler-known I/O operation enum.",
        doriac::compiler_known_io::IO_TARGET => "Compiler-known I/O target enum.",
        doriac::compiler_known_io::IO_ERROR_REASON => "Compiler-known I/O reason enum with stable portable categories; host-specific codes remain in `IoError::$systemCode`.",
        doriac::compiler_known_io::UTF8_INPUT_SOURCE => "Compiler-known UTF-8 input-source enum.",
        doriac::compiler_known_io::IO_ERROR => "Compiler-known checked `Error` carrying readonly `message`, `operation`, `target`, `reason`, and nullable `systemCode` and `transferredByteCount` properties. Optional byte progress distinguishes no reported progress (`null`) from a reported count, including zero.",
        doriac::compiler_known_io::INVALID_UTF8_ERROR => "Compiler-known checked `Error` carrying readonly `message`, `source`, `validByteCount`, and nullable `invalidByteCount` properties.",
        _ => return None,
    })
}

/// The types of `Doria\Std\Ffi`.
fn foreign_type_documentation(name: &str) -> Option<&'static str> {
    if let Some(encoding) = foreign::ForeignStringEncoding::from_source_name(name) {
        return Some(doriac::foreign_strings::type_documentation(encoding));
    }
    if let Some(boundary) = foreign::CBoundaryType::from_source_name(name) {
        use foreign::CBoundaryType;
        return Some(match boundary {
            CBoundaryType::Char => "C's `char`: 8 bits, signed or unsigned as the target's C compiler has it. Make one with `CChar::from($integer)`, which panics when the value does not fit, or `CChar::tryFrom($integer)`, which returns null.",
            CBoundaryType::Long => "C's `long`: 64 bits on Linux and macOS, 32 bits on Windows. Make one with `CLong::from($integer)`, which panics when the value does not fit this target, or `CLong::tryFrom($integer)`, which returns null. `Int64::from($long)` gives an integer to calculate with.",
            CBoundaryType::UnsignedLong => "C's `unsigned long`: 64 bits on Linux and macOS, 32 bits on Windows. Make one with `CUnsignedLong::from($integer)`, which panics when the value does not fit this target, or `CUnsignedLong::tryFrom($integer)`, which returns null. `UInt64::from($long)` gives an integer to calculate with.",
            CBoundaryType::Size => "C's `size_t`, the unsigned type of a size or a count. Make one with `CSize::from($integer)`, which panics when the value is negative or does not fit this target, or `CSize::tryFrom($integer)`, which returns null. `Int::from($size)` gives an integer to calculate with.",
            CBoundaryType::PointerDifference => "C's `ptrdiff_t`, the signed type of a distance between two addresses. Make one with `CPointerDifference::from($integer)`, which panics when the value does not fit this target, or `CPointerDifference::tryFrom($integer)`, which returns null.",
            CBoundaryType::WideChar => "C's `wchar_t`: 32 bits on Linux and macOS, 16 bits on Windows. Make one with `CWideChar::from($integer)`, which panics when the value does not fit this target, or `CWideChar::tryFrom($integer)`, which returns null.",
        });
    }
    Some(match name {
        foreign::POINTER => "An address C lends for reading, `const T *` in C. A pointer is one machine word, copies like a number and is never null; `?Pointer<T>` is the pointer that may be null. Copying, comparing with `==` and reading `$address` are safe. `read`, `offset` and `Pointer::cast` need an unsafe context. `Pointer<Opaque>` is `const void *`.",
        foreign::WRITABLE_POINTER => "An address C lends for reading and writing, `T *` in C. A pointer is one machine word, copies like a number and is never null; `?WritablePointer<T>` is the pointer that may be null. Copying, comparing with `==` and reading `$address` are safe. `read`, `write`, `offset` and `WritablePointer::cast` need an unsafe context. `Pointer::from($pointer)` gives the readonly form. `WritablePointer<Opaque>` is `void *`.",
        foreign::OPAQUE => "Memory whose contents the program does not know, C's `void` behind a pointer. It is only a pointee: `Pointer<Opaque>` is `const void *` and `WritablePointer<Opaque>` is `void *`.",
        ffi::FOREIGN_CALL => "What the last foreign call left behind. `ForeignCall::lastSystemCode` is the error code a function declared with `#[CaptureSystemCode]` saved on this thread.",
        ffi::HANDLE => "Hands a Doria value to C as a `WritablePointer<Opaque>` and takes it back. `Handle::create($value)` gives the value to the handle. In an unsafe context, `Handle::borrow<T>($handle)` lends it until the context ends, and `Handle::reclaim<T>($handle)` takes it back, which ends the handle.",
        ffi::PLATFORM => "The operating system and processor the program is built for. A branch on these constants that is false for the target is checked and left out of the program, so each platform's foreign functions link only where they exist.",
        ffi::OPERATING_SYSTEM => "An operating system a program can be built for. `Platform::operatingSystem` is the one this build targets.",
        ffi::ARCHITECTURE => "A processor architecture a program can be built for. `Platform::architecture` is the one this build targets.",
        ffi::SYSTEM_CODE_SOURCE => "Where a foreign function reports its error code: C's `errno`, or `GetLastError` on Windows. `#[CaptureSystemCode]` takes one.",
        ffi::LIBRARY => "Names the native library an `extern \"C\"` block binds to. The project's configuration says where each platform finds that library. A block without it binds to the platform's C runtime.",
        ffi::LINK_NAME => "Gives the C symbol of a foreign function whose Doria name differs from it.",
        ffi::VARIADIC => "Marks a foreign function that is variadic in C, with the number of parameters before the `...`. Declare one Doria function for each argument list the program calls it with.",
        ffi::CAPTURE_SYSTEM_CODE => "Saves the error code the function sets, straight after each call, where `ForeignCall::lastSystemCode` returns it.",
        ffi::NON_BLOCKING => "States that a foreign function never waits, so property hooks may call it.",
        _ => return None,
    })
}
