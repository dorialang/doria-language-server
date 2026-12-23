//! Declarations written with `extern "C"`: foreign functions, C-callable
//! functions, structs and unions.

use doriac::ast::{ForeignAggregateDecl, ForeignAggregateKind, ForeignFieldDecl, Item, Program};
use doriac::attributes::AttributeTarget;
use doriac::collections::HashMap;
use doriac::foreign::{ForeignAggregateFacts, ForeignBinding, ForeignType, SystemCodeSource};
use doriac::semantics::SemanticInfo;
use doriac::source::{SourceId, Span};
use doriac::types::ResolvedType;

use super::{
    append_documentation, display_resolved_type, non_nullable_type, ImpliedLinkName,
    SemanticCompletion,
};

const UNION_ACCESS: &str = "The members of a union share its storage. Reading one needs an unsafe context; writing one does not.";

/// The foreign structs and unions of a compilation, by canonical name.
#[derive(Debug, Clone, Default)]
pub(super) struct ForeignAggregates(HashMap<String, ForeignAggregateFacts>);

/// How construction reads: every argument a field, and the fields' names.
pub(super) struct ForeignConstruction {
    pub(super) signature: String,
    pub(super) parameter_names: Vec<String>,
}

impl ForeignAggregates {
    pub(super) fn new(info: &SemanticInfo) -> Self {
        Self(info.foreign_aggregates.clone())
    }

    /// The struct or union a value of `ty` is.
    pub(super) fn of<'a>(
        &'a self,
        ty: &'a ResolvedType,
    ) -> Option<(&'a str, &'a ForeignAggregateFacts)> {
        let ResolvedType::Foreign(foreign) = non_nullable_type(ty) else {
            return None;
        };
        let ForeignType::Aggregate(aggregate) = foreign.as_ref() else {
            return None;
        };
        let (name, facts) = self.0.get_key_value(&aggregate.name)?;
        Some((name.as_str(), facts))
    }

    pub(super) fn get(&self, name: &str) -> Option<&ForeignAggregateFacts> {
        self.0.get(name)
    }

    /// Whether `ty` has a size, as reading, writing and stepping through a
    /// pointer need.
    pub(super) fn is_sized(&self, ty: &ResolvedType) -> bool {
        match ty {
            ResolvedType::Foreign(foreign) => match foreign.as_ref() {
                ForeignType::Opaque => false,
                ForeignType::Aggregate(aggregate) => self
                    .get(&aggregate.name)
                    .is_none_or(|facts| facts.layout.is_some()),
                _ => true,
            },
            _ => true,
        }
    }

    pub(super) fn field_completions(&self, ty: &ResolvedType) -> Option<Vec<SemanticCompletion>> {
        let (name, facts) = self.of(ty)?;
        Some(
            facts
                .fields
                .iter()
                .map(|field| SemanticCompletion {
                    label: field.name.clone(),
                    kind: 10,
                    detail: field_signature(&field.ty, &field.name),
                    documentation: Some(field_documentation(name, facts.kind, &field.ty)),
                })
                .collect(),
        )
    }

    /// `SIZE` and `ALIGNMENT` of the struct or union `name`.
    pub(super) fn constant_completions(&self, name: &str) -> Vec<SemanticCompletion> {
        ["SIZE", "ALIGNMENT"]
            .into_iter()
            .filter_map(|constant| {
                let (signature, documentation) = self.constant(name, constant)?;
                Some(SemanticCompletion {
                    label: constant.to_string(),
                    kind: 21,
                    detail: signature,
                    documentation: Some(documentation),
                })
            })
            .collect()
    }

    /// The signature and documentation of a layout constant.
    pub(super) fn constant(&self, name: &str, constant: &str) -> Option<(String, String)> {
        let value = self.get(name)?.layout_constant(constant)?;
        let meaning = match constant {
            "SIZE" => "The size in bytes",
            _ => "The alignment in bytes",
        };
        Some((
            format!("const int {constant} = {value}"),
            format!("{meaning} of `{name}`, laid out by the C rules of this target."),
        ))
    }

    pub(super) fn construction(&self, name: &str) -> Option<ForeignConstruction> {
        let facts = self.get(name)?;
        facts.layout.as_ref()?;
        let parameters = facts
            .fields
            .iter()
            .map(|field| {
                let ty = match array_field(&field.ty) {
                    Some((element, _)) => {
                        format!("ArrayRegion<{}>", display_resolved_type(element))
                    }
                    None => display_resolved_type(&field.ty),
                };
                let optional = facts.kind == ForeignAggregateKind::Union
                    || field.default.is_some()
                    || array_field(&field.ty).is_some();
                format!(
                    "{ty} ${}{}",
                    field.name,
                    if optional { " = ..." } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        Some(ForeignConstruction {
            signature: format!("new {name}({parameters})"),
            parameter_names: facts
                .fields
                .iter()
                .map(|field| field.name.clone())
                .collect(),
        })
    }
}

fn array_field(ty: &ResolvedType) -> Option<(&ResolvedType, u64)> {
    match ty {
        ResolvedType::Foreign(foreign) => match foreign.as_ref() {
            ForeignType::FixedArray { element, length } => Some((element, *length)),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn field_signature(ty: &ResolvedType, name: &str) -> String {
    format!("{} ${name}", display_resolved_type(ty))
}

/// `extern "C" struct Name { ... }` as its declaration reads.
pub(super) fn aggregate_signature(declaration: &ForeignAggregateDecl) -> String {
    let access = match declaration.access {
        doriac::ast::MemberAccess::Internal => "internal ",
        doriac::ast::MemberAccess::External => "",
    };
    let head = format!(
        "{access}extern \"C\" {} {}",
        declaration.kind.keyword(),
        declaration.name
    );
    let Some(fields) = &declaration.fields else {
        return format!("{head};");
    };
    let fields = fields
        .iter()
        .map(|field| {
            format!(
                "    {} ${}{};",
                field.ty,
                field.name,
                if field.default.is_some() {
                    " = ..."
                } else {
                    ""
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{head}\n{{\n{fields}\n}}")
}

/// What a struct or union is, with its layout when checking established one.
pub(super) fn aggregate_documentation(
    kind: ForeignAggregateKind,
    has_fields: bool,
    facts: Option<&ForeignAggregateFacts>,
) -> String {
    if !has_fields {
        return "An incomplete C type. It has no size, so a program uses it only behind a pointer."
            .to_string();
    }
    let mut documentation = Some(
        match kind {
            ForeignAggregateKind::Struct => "A C struct. A value is copied like a number and holds its fields inline, laid out by the C rules of the target.",
            ForeignAggregateKind::Union => "A C union. A value is copied like a number, laid out by the C rules of the target. Build one with no arguments, every byte zero, or with exactly one named member.",
        }
        .to_string(),
    );
    if kind == ForeignAggregateKind::Union {
        append_documentation(&mut documentation, UNION_ACCESS);
    }
    if let Some(layout) = facts.and_then(|facts| facts.layout.as_ref()) {
        append_documentation(
            &mut documentation,
            &format!(
                "**C Layout:** Size {} and alignment {} on this target, also the constants `SIZE` and `ALIGNMENT`",
                byte_count(layout.size),
                byte_count(layout.align),
            ),
        );
    }
    documentation.unwrap_or_default()
}

fn byte_count(count: u64) -> String {
    format!("{count} byte{}", if count == 1 { "" } else { "s" })
}

/// What a field is, for its declaration and each access.
pub(super) fn field_documentation(
    owner: &str,
    kind: ForeignAggregateKind,
    ty: &ResolvedType,
) -> String {
    let mut documentation = Some(match kind {
        ForeignAggregateKind::Struct => format!("Field of the C struct `{owner}`."),
        ForeignAggregateKind::Union => {
            format!("Member of the C union `{owner}`. {UNION_ACCESS}")
        }
    });
    if let Some((element, length)) = array_field(ty) {
        let element = display_resolved_type(element);
        append_documentation(
            &mut documentation,
            &format!(
                "Reads as an `ArrayRegion<{element}>` of its {length} elements, or a `WritableArrayRegion<{element}>` from a writable place. Supply or assign it whole from a region of exactly {length} elements; left out of a construction, it is zero-filled."
            ),
        );
    }
    documentation.unwrap_or_default()
}

/// The declared type of a field, for a declaration checking did not reach.
pub(super) fn authored_field_signature(field: &ForeignFieldDecl) -> String {
    format!("{} ${}", field.ty, field.name)
}

/// How a declaration in an extern block reaches C.
pub(super) fn foreign_function_documentation(
    binding: Option<&ForeignBinding>,
    nonblocking: bool,
) -> String {
    let mut documentation = Some(match binding {
        Some(ForeignBinding {
            symbol,
            library: Some(library),
            ..
        }) => format!("**C Function:** `{symbol}` in the native library `{library}`"),
        Some(ForeignBinding { symbol, .. }) => {
            format!("**C Function:** `{symbol}` in the platform C runtime")
        }
        None => "**C Function**".to_string(),
    });
    append_documentation(&mut documentation, "Every call needs an unsafe context.");
    if let Some(fixed) = binding.and_then(|binding| binding.fixed_parameters) {
        append_documentation(
            &mut documentation,
            &format!(
                "**Variadic:** C receives the arguments after the first {} as variadic arguments",
                if fixed == 1 {
                    "one".to_string()
                } else {
                    fixed.to_string()
                }
            ),
        );
    }
    if let Some(source) = binding.and_then(|binding| binding.system_code) {
        let source = match source {
            SystemCodeSource::Errno => "`errno`",
            SystemCodeSource::WindowsLastError => "`GetLastError`",
        };
        append_documentation(
            &mut documentation,
            &format!(
                "**System Code:** Each call saves {source}, which `ForeignCall::lastSystemCode` then returns"
            ),
        );
    }
    if nonblocking {
        append_documentation(
            &mut documentation,
            "**Nonblocking:** The declaration states that the function never waits, so a property hook may call it",
        );
    }
    documentation.unwrap_or_default()
}

pub(super) const C_CALLABLE_DOCUMENTATION: &str = "**C-Callable:** C can call this function. Its name used as a value is its address, a C function pointer";

/// The foreign functions of `program` that bind the C symbol they are named
/// after.
pub(super) fn implied_link_names(
    info: &SemanticInfo,
    source: SourceId,
    program: &Program,
) -> Vec<ImpliedLinkName> {
    let link_name = doriac::compiler_known_ffi::LINK_NAME;
    let written = info
        .global_symbols
        .imports
        .iter()
        .find(|import| import.alias_span.source == source && import.target == link_name)
        .map_or(link_name, |import| import.alias.as_str());
    program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Function(function) => Some(function),
            _ => None,
        })
        .filter_map(|function| {
            let binding = info.foreign_bindings.get(&function.span)?;
            let identity = info
                .global_symbols
                .declarations
                .iter()
                .find(|declaration| declaration.name_span == function.name_span)
                .map(|declaration| &declaration.id);
            let stated = info.attributes.applications.iter().any(|application| {
                application.canonical_class_name == link_name
                    && matches!(
                        &application.target,
                        AttributeTarget::GlobalDeclaration { declaration, .. }
                            if Some(declaration) == identity
                    )
            });
            (!stated).then(|| ImpliedLinkName {
                name_span: function.name_span,
                symbol: binding.symbol.clone(),
                insert_at: Span {
                    end: function.modifier_prefix_span.start,
                    ..function.modifier_prefix_span
                },
                attribute: format!("#[{written}(\"{}\")] ", binding.symbol),
            })
        })
        .collect()
}
