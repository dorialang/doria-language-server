//! How the callables of a compilation read, wherever they are declared.

use std::collections::{HashMap, HashSet};

use doriac::ast::{ClassMember, FunctionDecl, Item, MemberAccess, Program};
use doriac::semantics::{ConstructorParameterSemanticRole, SemanticInfo};
use doriac::source::Span;

use super::function_signature;
use super::source_documentation::SafetySections;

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
    functions: HashMap<String, FreeFunction>,
}

impl CallablePresentation {
    /// Reads `info` and the authored programs of the same compilation.
    pub(crate) fn new<'a>(
        info: &SemanticInfo,
        programs: impl IntoIterator<Item = &'a Program>,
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
        for program in programs {
            presentation.safety.add_program(program);
            for item in &program.items {
                match item {
                    Item::Function(function) => {
                        let name = canonical_names
                            .get(&function.name_span)
                            .copied()
                            .unwrap_or(&function.name);
                        presentation.add_function(name, function);
                    }
                    Item::Class(class) => presentation.add_members(&class.members),
                    Item::Trait(declaration) => presentation.add_members(&declaration.members),
                    Item::Interface(interface) => {
                        for requirement in &interface.requirements {
                            presentation.add_callable(requirement);
                        }
                    }
                    _ => {}
                }
            }
        }
        presentation
    }

    fn add_members(&mut self, members: &[ClassMember]) {
        for member in members {
            if let ClassMember::Method(method) = member {
                self.add_callable(method);
            }
        }
    }

    fn add_callable(&mut self, function: &FunctionDecl) {
        if function.unsafe_span.is_some() {
            self.unsafe_callables.insert(function.span.authored());
        }
    }

    fn add_function(&mut self, name: &str, function: &FunctionDecl) {
        self.add_callable(function);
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
    pub(super) fn function(&self, name: &str) -> Option<&FreeFunction> {
        self.functions.get(name)
    }
}
