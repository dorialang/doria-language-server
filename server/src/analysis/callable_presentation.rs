//! How the callables of a compilation read, wherever they are declared.

use std::collections::{HashMap, HashSet};

use doriac::ast::{ClassMember, FunctionDecl, Item, MemberAccess, Program, TypeParamDecl};
use doriac::semantics::{ConstructorParameterSemanticRole, SemanticInfo};
use doriac::source::Span;

use super::function_signature;
use super::source_documentation::{SafetySections, SourceDocumentation};

/// What a call shows of a free function declared in any source.
#[derive(Debug, Clone)]
pub(super) struct FreeFunction {
    pub(super) declaration: Span,
    pub(super) signature: String,
    pub(super) parameter_names: Vec<String>,
}

/// How the compiler says each authored callable reads: a parameter's default
/// as written and, for a constructor, its role, keyed by the parameter's
/// declaration; and, keyed by the callable's own declaration, whether it is
/// unsafe and what its Safety section states. Signatures render from this so
/// that a declaration in an unopened file reads the same as one in the open
/// file.
#[derive(Debug, Clone, Default)]
pub(crate) struct CallablePresentation {
    defaults: HashMap<Span, String>,
    roles: HashMap<Span, ConstructorParameterSemanticRole>,
    unsafe_callables: HashSet<Span>,
    safety: SafetySections,
    documentation: HashMap<Span, SourceDocumentation>,
    functions: HashMap<String, FreeFunction>,
}

impl CallablePresentation {
    /// Reads `info` and the authored programs of the same compilation.
    pub(crate) fn new<'a>(
        info: &SemanticInfo,
        programs: impl IntoIterator<Item = (&'a Program, &'a str)>,
    ) -> Self {
        let defaults = info
            .callable_signatures
            .values()
            .flat_map(|signature| &signature.parameters)
            .chain(
                info.class_member_surfaces
                    .iter()
                    .flat_map(|surface| &surface.members)
                    .filter_map(|member| member.signature.as_ref())
                    .flat_map(|signature| &signature.parameters),
            )
            .filter_map(|parameter| Some((parameter.declaration?, parameter.default.clone()?)))
            .collect();
        let roles = info
            .constructor_parameters
            .iter()
            .map(|(span, parameter)| (*span, parameter.role.clone()))
            .collect();
        let mut presentation = Self {
            defaults,
            roles,
            ..Self::default()
        };
        let canonical_names = info
            .global_symbols
            .declarations
            .iter()
            .map(|declaration| (declaration.name_span, declaration.qualified_name.as_str()))
            .collect::<HashMap<_, _>>();
        for (program, text) in programs {
            presentation.safety.add_program(program);
            for function in authored_callables(program) {
                presentation.add_callable(function, text);
            }
            for item in &program.items {
                if let Item::Function(function) = item {
                    let name = canonical_names
                        .get(&function.name_span)
                        .copied()
                        .unwrap_or(&function.name);
                    presentation.add_function(name, function);
                }
            }
        }
        presentation
    }

    fn add_callable(&mut self, function: &FunctionDecl, text: &str) {
        if function.unsafe_span.is_some() {
            self.unsafe_callables.insert(function.span.authored());
        }
        if let Some(comment) = &function.documentation {
            self.documentation.insert(
                function.span.authored(),
                SourceDocumentation::of(text, comment),
            );
        }
    }

    fn add_function(&mut self, name: &str, function: &FunctionDecl) {
        let entry = FreeFunction {
            declaration: function.span,
            signature: function_signature(function, None, self),
            parameter_names: function
                .params
                .iter()
                .map(|parameter| parameter.name.clone())
                .collect(),
        };
        self.functions.insert(name.to_string(), entry);
    }

    pub(super) fn default_of(&self, declaration: Span) -> Option<&str> {
        self.defaults.get(&declaration).map(String::as_str)
    }

    /// The constructor role keyword a parameter is declared with, if any.
    pub(super) fn role_keyword(&self, declaration: Span) -> Option<&'static str> {
        match self.roles.get(&declaration)? {
            ConstructorParameterSemanticRole::Promoted {
                access: MemberAccess::Internal,
            } => Some("internal"),
            ConstructorParameterSemanticRole::Promoted {
                access: MemberAccess::External,
            } => None,
            ConstructorParameterSemanticRole::InheritedPropertyOverride { .. } => Some("override"),
            ConstructorParameterSemanticRole::ConstructorOnly => Some("parameter"),
        }
    }

    /// Whether every call of the callable declared at `declaration` needs an
    /// unsafe context because it is an `unsafe function`.
    pub(super) fn is_unsafe(&self, declaration: Span) -> bool {
        self.unsafe_callables.contains(&declaration.authored())
    }

    /// What the caller must uphold, as the Safety section states it.
    pub(super) fn safety(&self, declaration: Span) -> Option<&str> {
        self.safety.get(declaration)
    }

    /// The free function `name`, its canonical name, from any source.
    /// What the comment on the callable at `declaration` says, with every
    /// obligation its callers have.
    pub(super) fn documentation(&self, declaration: Span) -> Option<String> {
        self.documentation
            .get(&declaration.authored())
            .cloned()
            .unwrap_or_default()
            .with_safety(self.safety(declaration))
            .markdown()
    }

    pub(super) fn function(&self, name: &str) -> Option<&FreeFunction> {
        self.functions.get(name)
    }
}

/// Every function, method and requirement `program` declares.
pub(super) fn authored_callables(program: &Program) -> impl Iterator<Item = &FunctionDecl> {
    program.items.iter().flat_map(|item| {
        let (function, members, requirements): (_, &[ClassMember], &[FunctionDecl]) = match item {
            Item::Function(function) => (Some(function), &[], &[]),
            Item::Class(class) => (None, &class.members, &[]),
            Item::Trait(declaration) => (None, &declaration.members, &[]),
            Item::Interface(interface) => (None, &[], &interface.requirements),
            _ => (None, &[], &[]),
        };
        function
            .into_iter()
            .chain(members.iter().filter_map(|member| match member {
                ClassMember::Method(method) => Some(method),
                _ => None,
            }))
            .chain(requirements)
    })
}

/// Every declaration of `program` that takes type parameters, with the span
/// they are in scope for.
pub(super) fn type_parameter_scopes(
    program: &Program,
) -> impl Iterator<Item = (Span, &[TypeParamDecl])> {
    program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Class(class) => Some((class.span, class.type_params.as_slice())),
            Item::Trait(declaration) => {
                Some((declaration.span, declaration.type_params.as_slice()))
            }
            Item::Interface(interface) => Some((interface.span, interface.type_params.as_slice())),
            Item::Enum(definition) => Some((definition.span, definition.type_params.as_slice())),
            _ => None,
        })
        .chain(
            authored_callables(program)
                .map(|function| (function.span, function.type_params.as_slice())),
        )
}
