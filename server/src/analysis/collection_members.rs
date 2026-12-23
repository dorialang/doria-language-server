//! Members of arrays and collections. Hovers and completion read this one
//! list; the compiler decides which calls are valid.

use doriac::types::ResolvedType;

use super::{collection_receiver_type, display_nullable_resolved_type, display_resolved_type};
use super::{list_algorithm_completions, SemanticCompletion};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CollectionAccess {
    Readonly,
    /// The call changes the collection.
    Writable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CollectionMember {
    pub(super) name: &'static str,
    /// `None` for a property.
    pub(super) parameters: Option<String>,
    /// `None` when the member's type has no name in source.
    pub(super) result: Option<String>,
    pub(super) access: CollectionAccess,
    pub(super) documentation: &'static str,
}

impl CollectionMember {
    fn method(
        name: &'static str,
        parameters: impl Into<String>,
        result: impl Into<String>,
        documentation: &'static str,
    ) -> Self {
        Self {
            name,
            parameters: Some(parameters.into()),
            result: Some(result.into()),
            access: CollectionAccess::Readonly,
            documentation,
        }
    }

    fn change(
        name: &'static str,
        parameters: impl Into<String>,
        result: impl Into<String>,
        documentation: &'static str,
    ) -> Self {
        Self {
            access: CollectionAccess::Writable,
            ..Self::method(name, parameters, result, documentation)
        }
    }

    fn property(name: &'static str, result: Option<String>, documentation: &'static str) -> Self {
        Self {
            name,
            parameters: None,
            result,
            access: CollectionAccess::Readonly,
            documentation,
        }
    }

    fn completion(self) -> SemanticCompletion {
        let name = self.name;
        let (kind, detail) = match (&self.parameters, &self.result) {
            (Some(parameters), result) => (
                2,
                format!(
                    "function {name}({parameters}): {}",
                    result.as_deref().unwrap_or("void")
                ),
            ),
            (None, Some(result)) => (10, format!("{result} ${name}")),
            (None, None) => (10, format!("${name}")),
        };
        SemanticCompletion {
            label: name.to_string(),
            kind,
            detail,
            documentation: Some(self.documentation.to_string()),
        }
    }
}

/// The members `receiver` offers after `->`: those that change it only with
/// `writable` access.
pub(super) fn completions(receiver: &ResolvedType, writable: bool) -> Vec<SemanticCompletion> {
    let mut completions = list_algorithm_completions(receiver).unwrap_or_default();
    completions.extend(
        members(receiver)
            .into_iter()
            .filter(|member| writable || member.access == CollectionAccess::Readonly)
            .map(CollectionMember::completion),
    );
    completions
}

pub(super) fn method(receiver: &ResolvedType, name: &str) -> Option<CollectionMember> {
    members(receiver)
        .into_iter()
        .find(|member| member.name == name && member.parameters.is_some())
}

pub(super) fn property(receiver: &ResolvedType, name: &str) -> Option<CollectionMember> {
    members(receiver)
        .into_iter()
        .find(|member| member.name == name && member.parameters.is_none())
}

pub(super) fn members(receiver: &ResolvedType) -> Vec<CollectionMember> {
    use CollectionMember as Member;

    let collection = collection_receiver_type(receiver);
    let mut members = match collection {
        ResolvedType::TypedArray(element) => {
            let value = value_parameter(element);
            return vec![
                Member::method(
                    "get",
                    "int $index",
                    display_nullable_resolved_type(element),
                    "Returns the value at the given index, or `null` when the index is out of range. `$array[$index]` panics instead.",
                ),
                Member::method(
                    "contains",
                    value,
                    "bool",
                    "Reports whether this array contains an equal value.",
                ),
                Member::property(
                    "length",
                    Some("int".to_string()),
                    "The number of values in this array.",
                ),
            ];
        }
        ResolvedType::List(element) => {
            let value = value_parameter(element);
            vec![
                Member::change(
                    "add",
                    value.clone(),
                    "void",
                    "Appends a value to this writable list.",
                ),
                Member::change(
                    "insertAt",
                    format!("int $index, {value}"),
                    "void",
                    "Inserts a value at the given index in this writable list.",
                ),
                Member::change(
                    "removeAt",
                    "int $index",
                    display_resolved_type(element),
                    "Removes and returns the value at the given index.",
                ),
                Member::change(
                    "pop",
                    "",
                    display_nullable_resolved_type(element),
                    "Removes and returns the final value, or `null` when the list is empty.",
                ),
                Member::method(
                    "get",
                    "int $index",
                    display_nullable_resolved_type(element),
                    "Returns the value at the given index, or `null` when the index is out of range. `$list[$index]` panics instead.",
                ),
                Member::method(
                    "contains",
                    value.clone(),
                    "bool",
                    "Reports whether this list contains an equal value.",
                ),
                Member::method(
                    "indexOf",
                    value.clone(),
                    "?int",
                    "Returns the first equal position, or `null` when the value is absent.",
                ),
                Member::change(
                    "remove",
                    value,
                    "bool",
                    "Removes the first equal value from this writable list and reports whether it changed.",
                ),
            ]
        }
        ResolvedType::Dictionary(key, value) | ResolvedType::SortedDictionary(key, value) => {
            let key = format!("{} $key", display_resolved_type(key));
            vec![
                Member::change(
                    "set",
                    format!("{key}, {}", value_parameter(value)),
                    "void",
                    "Stores a value for the key in this writable dictionary.",
                ),
                Member::method(
                    "get",
                    key.clone(),
                    display_nullable_resolved_type(value),
                    "Returns the value for the key, or `null` when the key is absent.",
                ),
                Member::method(
                    "containsKey",
                    key.clone(),
                    "bool",
                    "Reports whether this dictionary contains the key.",
                ),
                Member::method(
                    "containsValue",
                    value_parameter(value),
                    "bool",
                    "Reports whether this dictionary contains an equal value.",
                ),
                Member::change(
                    "remove",
                    key,
                    display_nullable_resolved_type(value),
                    "Removes and returns the value for the key, or `null` when the key is absent.",
                ),
                Member::property(
                    "keys",
                    None,
                    "A readonly projection of this dictionary's keys.",
                ),
                Member::property(
                    "values",
                    None,
                    "A readonly projection of this dictionary's values.",
                ),
            ]
        }
        ResolvedType::Set(element) => {
            let mut members = set_members(element);
            members.extend(set_algebra(
                &display_resolved_type(collection),
                [
                    "Returns a set containing values from either set.",
                    "Returns a set containing values present in both sets.",
                    "Returns a set containing values absent from the other set.",
                ],
            ));
            members
        }
        ResolvedType::SortedSet(element) => {
            let mut members = set_members(element);
            members.extend(set_algebra(
                &display_resolved_type(collection),
                [
                    "Returns a sorted set containing values from either set.",
                    "Returns a sorted set containing values present in both sets.",
                    "Returns a sorted set containing values absent from the other set.",
                ],
            ));
            members
        }
        ResolvedType::PriorityQueue(element) => {
            let removed = display_nullable_resolved_type(element);
            vec![
                Member::change(
                    "push",
                    value_parameter(element),
                    "void",
                    "Adds a value to this writable min-priority queue.",
                ),
                Member::change(
                    "pop",
                    "",
                    removed.clone(),
                    "Removes and returns the minimum value, or `null` when the queue is empty.",
                ),
                Member::method(
                    "contains",
                    value_parameter(element),
                    "bool",
                    "Reports whether this queue contains an equal value.",
                ),
                Member::property(
                    "peek",
                    Some(removed),
                    "The minimum value without removing it, or `null` when empty.",
                ),
            ]
        }
        ResolvedType::Deque(element) => {
            let value = value_parameter(element);
            let removed = display_nullable_resolved_type(element);
            const PUSH: &str = "Adds a value at the selected end of this writable deque.";
            const POP: &str =
                "Removes and returns the value at the selected end, or `null` when the deque is empty.";
            vec![
                Member::change("pushFront", value.clone(), "void", PUSH),
                Member::change("pushBack", value.clone(), "void", PUSH),
                Member::change("popFront", "", removed.clone(), POP),
                Member::change("popBack", "", removed.clone(), POP),
                Member::method(
                    "contains",
                    value,
                    "bool",
                    "Reports whether this deque contains an equal value.",
                ),
                Member::property(
                    "peekFront",
                    Some(removed.clone()),
                    "The front value without removing it, or `null` when empty.",
                ),
                Member::property(
                    "peekBack",
                    Some(removed),
                    "The back value without removing it, or `null` when empty.",
                ),
            ]
        }
        _ => return Vec::new(),
    };
    if let ResolvedType::List(element)
    | ResolvedType::Set(element)
    | ResolvedType::SortedSet(element) = collection
    {
        let value = display_nullable_resolved_type(element);
        members.extend([
            Member::property(
                "first",
                Some(value.clone()),
                "The first value in collection iteration order, or `null` when empty.",
            ),
            Member::property(
                "last",
                Some(value),
                "The last value in collection iteration order, or `null` when empty.",
            ),
        ]);
    }
    members.extend([
        Member::change(
            "clear",
            "",
            "void",
            "Empties this writable collection in place while preserving the collection for reuse.",
        ),
        Member::property(
            "count",
            Some("int".to_string()),
            "The number of values currently stored in this collection.",
        ),
        Member::property(
            "isEmpty",
            Some("bool".to_string()),
            "Reports whether this collection contains no values.",
        ),
    ]);
    members
}

fn set_members(element: &ResolvedType) -> Vec<CollectionMember> {
    let value = value_parameter(element);
    vec![
        CollectionMember::change(
            "add",
            value.clone(),
            "bool",
            "Adds a value and reports whether the set changed.",
        ),
        CollectionMember::change(
            "remove",
            value.clone(),
            "bool",
            "Removes a value and reports whether the set changed.",
        ),
        CollectionMember::method(
            "contains",
            value,
            "bool",
            "Reports whether this set contains the value.",
        ),
    ]
}

fn set_algebra(set: &str, documentation: [&'static str; 3]) -> Vec<CollectionMember> {
    ["union", "intersect", "difference"]
        .into_iter()
        .zip(documentation)
        .map(move |(name, documentation)| {
            CollectionMember::method(name, format!("{set} $other"), set, documentation)
        })
        .collect()
}

fn value_parameter(element: &ResolvedType) -> String {
    format!("{} $value", display_resolved_type(element))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::AnalysisSnapshot;
    use std::collections::HashSet;

    fn collections() -> [ResolvedType; 8] {
        let int = Box::new(ResolvedType::Integer(doriac::numeric::IntegerType::Int64));
        let string = Box::new(ResolvedType::String);
        [
            ResolvedType::TypedArray(int.clone()),
            ResolvedType::List(int.clone()),
            ResolvedType::Dictionary(string.clone(), int.clone()),
            ResolvedType::SortedDictionary(string, int.clone()),
            ResolvedType::Set(int.clone()),
            ResolvedType::SortedSet(int.clone()),
            ResolvedType::PriorityQueue(int.clone()),
            ResolvedType::Deque(int),
        ]
    }

    /// What the editor offers at the end of `text`, in a function whose
    /// parameter `$values` has the type and access `parameter` states.
    fn offered(parameter: &str, access: &str) -> HashSet<String> {
        let head = format!("function use({parameter} $values): void {{ $values{access}");
        let source = format!("{head}count; }}");
        AnalysisSnapshot::analyze("members.doria", &source)
            .member_completions_at_offset(head.len())
            .unwrap_or_else(|| panic!("no completion for {source}"))
            .into_iter()
            .map(|completion| completion.label)
            .collect()
    }

    fn arguments(parameters: &str) -> String {
        parameters
            .split(", ")
            .filter(|parameter| !parameter.is_empty())
            .map(|parameter| match parameter.rsplit_once(' ').unwrap() {
                ("int", _) => "1",
                ("string", _) => "\"a\"",
                (_, name) => name,
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    #[test]
    fn the_compiler_accepts_every_listed_member() {
        for receiver in collections() {
            let collection = display_resolved_type(&receiver);
            let listed = members(&receiver);
            assert!(!listed.is_empty(), "{collection}");
            for member in listed {
                let name = member.name;
                let mode = match member.access {
                    CollectionAccess::Readonly => "",
                    CollectionAccess::Writable => "writable ",
                };
                let use_ = match (&member.parameters, &member.result) {
                    (Some(parameters), Some(result)) if result == "void" => {
                        format!("$values->{name}({});", arguments(parameters))
                    }
                    (Some(parameters), Some(result)) => {
                        format!(
                            "{result} $found = $values->{name}({});",
                            arguments(parameters)
                        )
                    }
                    (None, Some(result)) => format!("{result} $found = $values->{name};"),
                    (_, None) => {
                        let element = if name == "keys" { "string" } else { "int" };
                        format!("foreach ($values->{name} as {element} $found) {{}}")
                    }
                };
                let program = |mode: &str| {
                    format!("function use({mode}{collection} $values, {collection} $other): void {{ {use_} }}")
                };
                let diagnostics = |source: &str| {
                    AnalysisSnapshot::analyze("member.doria", source)
                        .diagnostics()
                        .to_vec()
                };
                let source = program(mode);
                let found = diagnostics(&source);
                assert!(found.is_empty(), "{source}\n{found:#?}");
                if member.access == CollectionAccess::Writable {
                    let source = program("");
                    assert!(!diagnostics(&source).is_empty(), "{source}");
                }
            }
        }
    }

    #[test]
    fn completion_offers_the_members_of_every_collection() {
        let labels = |names: &[&str]| -> HashSet<String> {
            names.iter().map(|name| (*name).to_string()).collect()
        };
        let list = [
            "map", "filter", "reduce", "get", "contains", "indexOf", "first", "last", "count",
            "isEmpty",
        ];
        assert_eq!(offered("List<int>", "->"), labels(&list));
        let changes = ["add", "insertAt", "removeAt", "pop", "remove", "clear"];
        assert_eq!(
            offered("writable List<int>", "->"),
            labels(&[&list[..], &changes[..]].concat())
        );
        assert_eq!(offered("?List<int>", "?->"), labels(&list));
        assert_eq!(
            offered("int[]", "->"),
            labels(&["get", "getRegion", "contains", "length"])
        );
        assert_eq!(
            offered("Dictionary<string, int>", "->"),
            labels(&[
                "get",
                "containsKey",
                "containsValue",
                "keys",
                "values",
                "count",
                "isEmpty"
            ])
        );
        assert_eq!(
            offered("Set<int>", "->"),
            labels(&[
                "contains",
                "union",
                "intersect",
                "difference",
                "first",
                "last",
                "count",
                "isEmpty"
            ])
        );
        assert_eq!(
            offered("writable PriorityQueue<int>", "->"),
            labels(&["push", "pop", "contains", "peek", "clear", "count", "isEmpty"])
        );
        assert_eq!(
            offered("Deque<int>", "->"),
            labels(&["contains", "peekFront", "peekBack", "count", "isEmpty"])
        );
    }
}
