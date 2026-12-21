//! Members the compiler's type model defines: regions and owned foreign
//! strings, pointers, C boundary values and handles.
//!
//! The compiler's tables own each member's name, kind, documentation and
//! need for an unsafe context. This module writes their signatures.

use doriac::byte_intrinsics::{self, ByteIntrinsic, ByteMemberKind, RegionCompanion};
use doriac::foreign::{ForeignType, PointerAccess};
use doriac::foreign_handles::{self, HandleFamily, HandleOperation};
use doriac::pointer_intrinsics::{
    self, BoundaryConversion, ForeignCompanion, PointerMember, PointerMemberKind, PointerOperation,
};
use doriac::string_surface::{self, StringMemberKind};
use doriac::symbols::ReceiverMode;
use doriac::types::{ResolvedType, SharedHandleKind};

use super::foreign_declarations::ForeignAggregates;
use super::{display_resolved_type, non_nullable_type, SemanticCompletion};

const LAST_SYSTEM_CODE_DOCUMENTATION: &str = "The error code the last foreign call declared with `#[CaptureSystemCode]` saved on this thread, or 0 before any such call. Read it right after the call that reports a failure.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IntrinsicMemberKind {
    Method,
    StaticMethod,
    Property,
    StaticProperty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IntrinsicParameter {
    mode: &'static str,
    ty: String,
    name: String,
    /// The type comes from the argument, so a call shows the argument's.
    inferred: bool,
}

impl IntrinsicParameter {
    fn typed(ty: impl Into<String>, name: &str) -> Self {
        Self {
            mode: "",
            ty: ty.into(),
            name: name.to_string(),
            inferred: false,
        }
    }

    fn inferred(ty: impl Into<String>, name: &str) -> Self {
        Self {
            inferred: true,
            ..Self::typed(ty, name)
        }
    }

    fn with_mode(self, mode: &'static str) -> Self {
        Self { mode, ..self }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct IntrinsicMember {
    pub(super) name: &'static str,
    pub(super) kind: IntrinsicMemberKind,
    pub(super) documentation: &'static str,
    owner: String,
    type_parameter: Option<&'static str>,
    parameters: Vec<IntrinsicParameter>,
    result: String,
    receiver_mode: Option<ReceiverMode>,
    requires_unsafe: bool,
    /// The signature as the compiler already writes it, when it does.
    source_signature: Option<String>,
}

impl IntrinsicMember {
    /// The member as one call uses it: the types of its arguments, by
    /// parameter, and of its result.
    pub(super) fn at_call(mut self, arguments: &[Option<String>], result: Option<String>) -> Self {
        for (parameter, argument) in self.parameters.iter_mut().zip(arguments) {
            if let (true, Some(argument)) = (parameter.inferred, argument) {
                parameter.ty.clone_from(argument);
            }
        }
        if let Some(result) = result {
            self.result = result;
            self.type_parameter = None;
        }
        self
    }

    pub(super) fn parameter_names(&self) -> Vec<String> {
        self.parameters
            .iter()
            .map(|parameter| parameter.name.clone())
            .collect()
    }

    pub(super) fn signature(&self) -> String {
        if let Some(signature) = &self.source_signature {
            return signature.clone();
        }
        match self.kind {
            IntrinsicMemberKind::Property => return format!("{} ${}", self.result, self.name),
            IntrinsicMemberKind::StaticProperty => {
                return format!("static {} ${}", self.result, self.name);
            }
            IntrinsicMemberKind::Method | IntrinsicMemberKind::StaticMethod => {}
        }
        let mut modifiers = String::new();
        if self.kind == IntrinsicMemberKind::StaticMethod {
            modifiers.push_str("static ");
        }
        match self.receiver_mode {
            Some(ReceiverMode::Writable) => modifiers.push_str("writable "),
            Some(ReceiverMode::Consuming) => modifiers.push_str("consuming "),
            Some(ReceiverMode::Readonly) | None => {}
        }
        if self.requires_unsafe {
            modifiers.push_str("unsafe ");
        }
        let type_parameter = self
            .type_parameter
            .map(|parameter| format!("<{parameter}>"))
            .unwrap_or_default();
        let parameters = self
            .parameters
            .iter()
            .map(|parameter| format!("{}{} ${}", parameter.mode, parameter.ty, parameter.name))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{modifiers}function {}::{}{type_parameter}({parameters}): {}",
            self.owner, self.name, self.result
        )
    }

    fn completion(self) -> SemanticCompletion {
        SemanticCompletion {
            label: self.name.to_string(),
            kind: match self.kind {
                IntrinsicMemberKind::Property | IntrinsicMemberKind::StaticProperty => 10,
                IntrinsicMemberKind::Method | IntrinsicMemberKind::StaticMethod => 2,
            },
            detail: self.signature(),
            documentation: Some(self.documentation.to_string()),
        }
    }
}

/// The members of `receiver` that need only readonly access, or every member
/// when `writable` access is available.
pub(super) fn instance_completions(
    receiver: &ResolvedType,
    writable: bool,
    aggregates: &ForeignAggregates,
) -> Vec<SemanticCompletion> {
    instance_members(receiver, aggregates)
        .into_iter()
        .filter(|member| writable || member.receiver_mode != Some(ReceiverMode::Writable))
        .map(IntrinsicMember::completion)
        .collect()
}

pub(super) fn static_completions(class: &str) -> Vec<SemanticCompletion> {
    static_members(class)
        .into_iter()
        .map(IntrinsicMember::completion)
        .collect()
}

pub(super) fn instance_member(
    receiver: &ResolvedType,
    name: &str,
    aggregates: &ForeignAggregates,
) -> Option<IntrinsicMember> {
    instance_members(receiver, aggregates)
        .into_iter()
        .find(|member| member.name == name)
}

/// The static member `name` of the compiler-known type `class` names.
pub(super) fn static_member(class: &str, name: &str) -> Option<IntrinsicMember> {
    static_members(class)
        .into_iter()
        .find(|member| member.name == name)
}

/// The hover of a static member written on a prelude type, for text the
/// compiler could not analyze.
pub(crate) fn companion_member_hover(class: &str, name: &str) -> Option<String> {
    let member = static_member(class, name)?;
    Some(format!(
        "```doria\n{}\n```\n\n{}",
        member.signature(),
        member.documentation
    ))
}

/// Whether authored source can name static members on `class`.
pub(super) fn is_companion(class: &str) -> bool {
    !static_members(class).is_empty()
}

fn instance_members(
    receiver: &ResolvedType,
    aggregates: &ForeignAggregates,
) -> Vec<IntrinsicMember> {
    let receiver = non_nullable_type(receiver);
    match receiver {
        ResolvedType::Foreign(foreign) => {
            if let ForeignType::Pointer { access, pointee } = foreign.as_ref() {
                return pointer_intrinsics::instance_members(*access)
                    .iter()
                    .filter(|member| {
                        aggregates.is_sized(pointee) || !member.operation.needs_sized_pointee()
                    })
                    .map(|member| pointer_instance_member(receiver, pointee, member))
                    .collect();
            }
        }
        ResolvedType::SharedHandle(kind, _) => {
            return foreign_handles::instance_operation(*kind, foreign_handles::TO_HANDLE)
                .map(|family| {
                    handle_member(
                        family,
                        HandleOperation::Create,
                        display_resolved_type(receiver),
                    )
                })
                .into_iter()
                .collect();
        }
        _ => {}
    }
    [ByteMemberKind::Method, ByteMemberKind::Property]
        .into_iter()
        .flat_map(|kind| byte_intrinsics::members(receiver, kind))
        .map(|member| byte_member(receiver, member))
        .collect()
}

fn static_members(class: &str) -> Vec<IntrinsicMember> {
    if class == "String" {
        return string_surface::members(StringMemberKind::Companion)
            .filter(|member| member.is_executable())
            .map(string_companion_member)
            .collect();
    }
    let mut members = Vec::new();
    if class == doriac::compiler_known_ffi::FOREIGN_CALL {
        members.push(IntrinsicMember {
            name: doriac::compiler_known_ffi::LAST_SYSTEM_CODE,
            kind: IntrinsicMemberKind::StaticProperty,
            documentation: LAST_SYSTEM_CODE_DOCUMENTATION,
            owner: "ForeignCall".to_string(),
            type_parameter: None,
            parameters: Vec::new(),
            result: "int".to_string(),
            receiver_mode: None,
            requires_unsafe: false,
            source_signature: None,
        });
    }
    match ForeignCompanion::from_class_name(class) {
        Some(ForeignCompanion::Pointer(access)) => members.extend(
            pointer_intrinsics::static_members(access)
                .iter()
                .map(|member| pointer_static_member(access, member)),
        ),
        Some(ForeignCompanion::Boundary(boundary)) => members.extend(
            [BoundaryConversion::From, BoundaryConversion::TryFrom].map(|conversion| {
                let name = boundary.short_name();
                IntrinsicMember {
                    name: conversion.name(),
                    kind: IntrinsicMemberKind::StaticMethod,
                    documentation: conversion.documentation(),
                    owner: name.to_string(),
                    type_parameter: None,
                    parameters: vec![IntrinsicParameter::inferred("int", "value")],
                    result: match conversion {
                        BoundaryConversion::From => name.to_string(),
                        BoundaryConversion::TryFrom => format!("?{name}"),
                    },
                    receiver_mode: None,
                    requires_unsafe: false,
                    source_signature: None,
                }
            }),
        ),
        Some(ForeignCompanion::OwnedString(encoding)) => {
            members.extend(byte_static_members(&doriac::foreign_strings::owned_type(
                encoding,
            )));
        }
        None => {}
    }
    if let Some(ty) = byte_intrinsics::type_from_source_name(class) {
        members.extend(byte_static_members(&ty));
    }
    members.extend(RegionCompanion::from_class_name(class).map(region_from_pointer));
    let families = [
        HandleFamily::Owned,
        HandleFamily::Shared(SharedHandleKind::SharedReference),
        HandleFamily::Shared(SharedHandleKind::WritableSharedReference),
    ];
    members.extend(families.into_iter().flat_map(|family| {
        foreign_handles::static_members(family)
            .iter()
            .filter_map(move |name| foreign_handles::static_operation(class, name))
            .filter(move |(found, _)| *found == family)
            .map(|(family, operation)| {
                handle_member(family, operation, family.companion().to_string())
            })
    }));
    members
}

fn byte_static_members(ty: &ResolvedType) -> impl Iterator<Item = IntrinsicMember> + '_ {
    byte_intrinsics::members(ty, ByteMemberKind::StaticMethod)
        .into_iter()
        .map(|member| byte_member(ty, member))
}

fn byte_member(receiver: &ResolvedType, member: ByteIntrinsic) -> IntrinsicMember {
    IntrinsicMember {
        name: member.name,
        kind: match member.kind {
            ByteMemberKind::StaticMethod => IntrinsicMemberKind::StaticMethod,
            ByteMemberKind::Property => IntrinsicMemberKind::Property,
            ByteMemberKind::Method | ByteMemberKind::Index => IntrinsicMemberKind::Method,
        },
        documentation: member.documentation,
        owner: display_resolved_type(receiver),
        type_parameter: None,
        parameters: member
            .parameters
            .iter()
            .map(|parameter| {
                IntrinsicParameter::typed(display_resolved_type(&parameter.ty), parameter.name)
            })
            .collect(),
        result: display_resolved_type(&member.return_type),
        receiver_mode: member.receiver_mode,
        requires_unsafe: member.unsafe_operation.is_some(),
        source_signature: None,
    }
}

fn string_companion_member(member: &'static string_surface::StringMember) -> IntrinsicMember {
    IntrinsicMember {
        name: member.name,
        kind: IntrinsicMemberKind::StaticMethod,
        documentation: member.documentation,
        owner: "String".to_string(),
        type_parameter: None,
        parameters: member
            .parameters
            .iter()
            .map(|parameter| IntrinsicParameter::typed(parameter.ty.source(), parameter.name))
            .collect(),
        result: member.result.source(),
        receiver_mode: None,
        requires_unsafe: member.unsafe_operation.is_some(),
        source_signature: Some(member.signature()),
    }
}

/// `ByteRegion::fromPointer` and the other three region companions.
fn region_from_pointer(companion: RegionCompanion) -> IntrinsicMember {
    let element = if companion.typed { "T" } else { "uint8" };
    let [owner, pointer, length] = byte_intrinsics::FROM_POINTER_PARAMETERS;
    let owner_mode = match companion.pointer_access() {
        PointerAccess::Read => "",
        PointerAccess::Write => "writable ",
    };
    let name = companion.short_name();
    IntrinsicMember {
        name: byte_intrinsics::FROM_POINTER,
        kind: IntrinsicMemberKind::StaticMethod,
        documentation: companion.documentation(),
        owner: name.to_string(),
        type_parameter: companion.typed.then_some("T"),
        parameters: vec![
            IntrinsicParameter::inferred("Owner", owner).with_mode(owner_mode),
            IntrinsicParameter::inferred(
                format!("{}<{element}>", companion.pointer_access().short_name()),
                pointer,
            ),
            IntrinsicParameter::typed("int", length),
        ],
        result: if companion.typed {
            format!("{name}<T>")
        } else {
            name.to_string()
        },
        receiver_mode: None,
        requires_unsafe: true,
        source_signature: None,
    }
}

fn handle_member(
    family: HandleFamily,
    operation: HandleOperation,
    owner: String,
) -> IntrinsicMember {
    const HANDLE_TYPE: &str = "WritablePointer<Opaque>";
    let value = match family {
        HandleFamily::Owned => "T".to_string(),
        HandleFamily::Shared(kind) => format!("{}<T>", kind.source_name()),
    };
    let instance = operation == HandleOperation::Create && family != HandleFamily::Owned;
    let (parameters, result) = match operation {
        HandleOperation::Create if instance => (Vec::new(), HANDLE_TYPE.to_string()),
        HandleOperation::Create => (
            vec![IntrinsicParameter::inferred("T", "value").with_mode("take ")],
            HANDLE_TYPE.to_string(),
        ),
        HandleOperation::Reclaim | HandleOperation::Borrow => (
            vec![IntrinsicParameter::typed(HANDLE_TYPE, "handle")],
            value,
        ),
    };
    IntrinsicMember {
        name: operation.name(family),
        kind: if instance {
            IntrinsicMemberKind::Method
        } else {
            IntrinsicMemberKind::StaticMethod
        },
        documentation: operation.documentation(family),
        owner,
        type_parameter: (!instance).then_some("T"),
        parameters,
        result,
        receiver_mode: instance.then_some(ReceiverMode::Consuming),
        requires_unsafe: operation.unsafe_description().is_some(),
        source_signature: None,
    }
}

fn pointer_instance_member(
    receiver: &ResolvedType,
    pointee: &ResolvedType,
    member: &PointerMember,
) -> IntrinsicMember {
    let pointee = display_resolved_type(pointee);
    let same = display_resolved_type(receiver);
    let (parameters, result) = match member.operation {
        PointerOperation::Read { .. } => (Vec::new(), pointee),
        PointerOperation::Write { .. } => (
            vec![IntrinsicParameter::typed(pointee, "value")],
            "void".to_string(),
        ),
        PointerOperation::Offset => (vec![IntrinsicParameter::typed("int", "count")], same),
        PointerOperation::ByteOffset => (vec![IntrinsicParameter::typed("int", "bytes")], same),
        PointerOperation::Address => (Vec::new(), "uint64".to_string()),
        operation => unreachable!("`{operation:?}` is a companion operation"),
    };
    IntrinsicMember {
        name: member.name,
        kind: match member.kind {
            PointerMemberKind::Property => IntrinsicMemberKind::Property,
            PointerMemberKind::Method | PointerMemberKind::StaticMethod => {
                IntrinsicMemberKind::Method
            }
        },
        documentation: member.documentation,
        owner: display_resolved_type(receiver),
        type_parameter: None,
        parameters,
        result,
        receiver_mode: Some(ReceiverMode::Readonly),
        requires_unsafe: member.requires_unsafe(),
        source_signature: None,
    }
}

fn pointer_static_member(access: PointerAccess, member: &PointerMember) -> IntrinsicMember {
    let companion = access.short_name();
    let own = format!("{companion}<T>");
    let (type_parameter, parameters, result) = match member.operation {
        PointerOperation::Cast => (
            "T",
            vec![IntrinsicParameter::inferred(
                format!("{companion}<U>"),
                "pointer",
            )],
            own,
        ),
        PointerOperation::AddressOf => (
            "T",
            vec![
                IntrinsicParameter::inferred("T", "place").with_mode(match access {
                    PointerAccess::Read => "",
                    PointerAccess::Write => "writable ",
                }),
            ],
            own,
        ),
        PointerOperation::FromAddress => (
            "T",
            vec![IntrinsicParameter::typed("uint64", "address")],
            format!("?{own}"),
        ),
        PointerOperation::ToFunction => (
            "F",
            vec![IntrinsicParameter::typed("Pointer<Opaque>", "address")],
            "F".to_string(),
        ),
        PointerOperation::DropWriteAccess => (
            "T",
            vec![IntrinsicParameter::inferred(
                format!("{}<T>", PointerAccess::Write.short_name()),
                "pointer",
            )],
            own,
        ),
        operation => unreachable!("`{operation:?}` is an instance operation"),
    };
    IntrinsicMember {
        name: member.name,
        kind: IntrinsicMemberKind::StaticMethod,
        documentation: member.documentation,
        owner: companion.to_string(),
        type_parameter: Some(type_parameter),
        parameters,
        result,
        receiver_mode: None,
        requires_unsafe: member.requires_unsafe(),
        source_signature: None,
    }
}
