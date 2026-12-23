use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use doriac::ast::MemberAccess;
use doriac::attributes::{AttributeClassIdentity, AttributeClassSchema, AttributeSchemaParameter};
use doriac::names::{GlobalReferenceRole, GlobalSymbolId, GlobalSymbolKind, PackageIdentity};
use doriac::semantics::composition_rename::{CompositionRenameFacts, MemberRenameTarget};
use doriac::source::Span;
use doriac::trait_composition::EffectiveMemberOrigin;

use crate::analysis::{
    AnalysisSnapshot, AttributeParameterIdentity, AttributeParameterSpelling,
    ComposedSourcePresentation, HierarchyClass, HierarchyContext, HierarchyMember, ImpliedLinkName,
    MemberIdentity, MemberKind, MemberOccurrence, ParameterOccurrence, ParameterRole,
};
use crate::workspace_graph::PackagePlacement;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct AliasIdentity {
    pub(crate) uri: String,
    pub(crate) target: GlobalSymbolId,
    pub(crate) alias: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SymbolTarget {
    Canonical(GlobalSymbolId),
    Alias(AliasIdentity),
    AttributeParameter(AttributeParameterIdentity),
    Member(MemberTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemberTarget {
    graph: String,
    identity: MemberIdentity,
    exact_declaration: Option<Span>,
    virtual_root: Option<Span>,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedLocation {
    pub(crate) uri: String,
    pub(crate) span: Span,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedEdit {
    pub(crate) uri: String,
    pub(crate) span: Span,
    pub(crate) replacement: String,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedHover {
    pub(crate) span: Span,
    pub(crate) markdown: String,
}

impl IndexedHover {
    /// The paragraphs this hover adds to one that already shows `shown`.
    pub(crate) fn beyond(&self, shown: &str) -> Option<String> {
        let shown = markdown_paragraphs(shown)
            .into_iter()
            .map(without_namespaces)
            .collect::<HashSet<_>>();
        let added = markdown_paragraphs(&self.markdown)
            .into_iter()
            .filter(|paragraph| !shown.contains(&without_namespaces(paragraph)))
            .collect::<Vec<_>>();
        (!added.is_empty()).then(|| added.join("\n\n"))
    }
}

/// `text` with every qualified name cut to its last segment, so that two
/// spellings of one declaration compare equal.
fn without_namespaces(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut segment = 0;
    for character in text.chars() {
        if character == '\\' && result.len() > segment {
            result.truncate(segment);
            continue;
        }
        result.push(character);
        if !(character == '_' || character.is_alphanumeric()) {
            segment = result.len();
        }
    }
    result
}

/// The paragraphs of `markdown`, each code fence whole.
fn markdown_paragraphs(markdown: &str) -> Vec<&str> {
    let mut paragraphs = Vec::new();
    let mut start = 0;
    let mut fenced = false;
    let mut offset = 0;
    for line in markdown.split_inclusive('\n') {
        if line.starts_with("```") {
            fenced = !fenced;
        } else if !fenced && line.trim().is_empty() {
            paragraphs.push(markdown[start..offset].trim());
            start = offset;
        }
        offset += line.len();
    }
    paragraphs.push(markdown[start..].trim());
    paragraphs.retain(|paragraph| !paragraph.is_empty());
    paragraphs
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexedCompletion {
    pub(crate) label: String,
    pub(crate) kind: u32,
    pub(crate) detail: String,
    pub(crate) documentation: Option<String>,
    pub(crate) insert_text: Option<String>,
    pub(crate) snippet: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexedImportCandidate {
    pub(crate) target: String,
    pub(crate) class_like: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexedTestSymbol {
    pub(crate) name: String,
    pub(crate) uri: String,
    pub(crate) span: Span,
    pub(crate) suite: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexedRole {
    Declaration,
    Reference,
    ImportTarget,
    AliasDeclaration,
    AliasUse,
}

#[derive(Debug, Clone)]
struct IndexedOccurrence {
    uri: String,
    span: Span,
    symbol: GlobalSymbolId,
    role: IndexedRole,
    source_spelling: String,
    alias: Option<AliasIdentity>,
    global_role: Option<GlobalReferenceRole>,
}

#[derive(Debug, Clone)]
struct IndexedAttributeParameterOccurrence {
    uri: String,
    span: Span,
    identity: AttributeParameterIdentity,
    name: String,
    declaration: bool,
    spelling: AttributeParameterSpelling,
}

#[derive(Debug, Clone)]
struct IndexedParameterOccurrence {
    graph: String,
    uri: String,
    occurrence: ParameterOccurrence,
}

/// Where a declaration stands in the project, whatever graph analyzed it.
type LocationKey = (String, usize, usize);

/// Every place in the project that names one parameter. A method that
/// overrides or implements another keeps its parameter names, so the methods
/// of one family share their parameters.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParameterLocations {
    pub(crate) declarations: Vec<IndexedLocation>,
    pub(crate) uses: Vec<IndexedLocation>,
    pub(crate) labels: Vec<IndexedLocation>,
    /// A method of the family is declared where no edit can reach it.
    pub(crate) fixed: bool,
}

#[derive(Debug, Clone)]
struct IndexedMemberOccurrence {
    graph: String,
    uri: String,
    occurrence: MemberOccurrence,
}

#[derive(Debug, Clone)]
struct IndexedHierarchyClass {
    uri: String,
    class: HierarchyClass,
}

#[derive(Debug, Clone)]
struct IndexedHierarchyMember {
    graph: String,
    member: HierarchyMember,
}

#[derive(Debug, Clone)]
struct DocumentSummary {
    graphs: Vec<String>,
    package: PackageIdentity,
    edition: doriac::names::Edition,
    namespace: Option<String>,
    visible_packages: BTreeSet<String>,
    declarations: Vec<(GlobalSymbolId, String, GlobalSymbolKind)>,
    imports: Vec<(String, String, Option<GlobalSymbolId>)>,
    compiler_known: Vec<(String, GlobalSymbolId, GlobalSymbolKind)>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OpenDocumentIndex {
    occurrences: Vec<IndexedOccurrence>,
    declaration_counts: HashMap<GlobalSymbolId, usize>,
    symbol_kinds: HashMap<GlobalSymbolId, GlobalSymbolKind>,
    implicit_imports: HashSet<GlobalSymbolId>,
    incomplete_packages: HashSet<PackageIdentity>,
    declaration_hovers: HashMap<GlobalSymbolId, String>,
    implied_link_names: HashMap<GlobalSymbolId, ImpliedLinkName>,
    symbol_access: HashMap<GlobalSymbolId, MemberAccess>,
    attribute_schemas: HashMap<AttributeClassIdentity, AttributeClassSchema>,
    attribute_parameter_occurrences: Vec<IndexedAttributeParameterOccurrence>,
    member_occurrences: Vec<IndexedMemberOccurrence>,
    parameter_occurrences: Vec<IndexedParameterOccurrence>,
    member_parents: HashMap<String, HashMap<GlobalSymbolId, GlobalSymbolId>>,
    hierarchy_classes: HashMap<String, HashMap<GlobalSymbolId, IndexedHierarchyClass>>,
    hierarchy_members: Vec<IndexedHierarchyMember>,
    test_symbols: Vec<IndexedTestSymbol>,
    documents: HashMap<String, DocumentSummary>,
    contracts: HashMap<String, doriac::semantics::contracts::ContractFacts>,
    composition_origins: HashMap<String, Vec<EffectiveMemberOrigin>>,
    composition_obligations: HashMap<String, Vec<doriac::trait_composition::MethodObligation>>,
    composition_rename: HashMap<String, CompositionRenameFacts>,
    composed_presentations: HashMap<String, ComposedSourcePresentation>,
    diagnostic_groups: HashMap<String, Vec<Vec<doriac::diagnostics::Diagnostic>>>,
    source_uris: HashMap<(String, doriac::source::SourceId), String>,
    accessor_declarations: HashMap<(String, Span), Span>,
    accessor_references: HashMap<(String, Span), Vec<Span>>,
    package_placements: HashMap<String, Vec<PackagePlacement>>,
}

/// Which packages a name lookup may reach from a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackageReach {
    /// The document's own package.
    OwnPackage,
    /// Every package the compiler lets the document name.
    Visible,
}

/// A source position that may not exist yet: the package it belongs to,
/// the packages it may name, and its namespace.
#[derive(Debug, Clone)]
pub(crate) struct TypeViewpoint<'a> {
    pub(crate) graph: &'a str,
    pub(crate) package: &'a str,
    pub(crate) visible_packages: &'a BTreeSet<String>,
    pub(crate) namespace: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SupertypeCandidate {
    /// The spelling to write in the new declaration's header.
    pub(crate) label: String,
    pub(crate) qualified_name: String,
    pub(crate) type_parameters: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SupertypeCandidates {
    pub(crate) classes: Vec<SupertypeCandidate>,
    pub(crate) interfaces: Vec<SupertypeCandidate>,
}

impl OpenDocumentIndex {
    #[cfg(test)]
    pub(crate) fn rebuild<'a>(
        documents: impl Iterator<Item = (String, &'a str, &'a AnalysisSnapshot)>,
    ) -> Self {
        let mut index = Self::default();
        for (graph, uri, snapshot) in documents {
            index.add_document(&graph, uri, snapshot);
        }
        index.finish()
    }

    pub(crate) fn finish(mut self) -> Self {
        let index = &mut self;
        index.occurrences.sort_by(|left, right| {
            (&left.uri, left.span.start, left.span.end).cmp(&(
                &right.uri,
                right.span.start,
                right.span.end,
            ))
        });
        index
            .attribute_parameter_occurrences
            .sort_by(|left, right| {
                (&left.uri, left.span.start, left.span.end).cmp(&(
                    &right.uri,
                    right.span.start,
                    right.span.end,
                ))
            });
        index.member_occurrences.sort_by(|left, right| {
            (
                &left.uri,
                left.occurrence.span.start,
                left.occurrence.span.end,
            )
                .cmp(&(
                    &right.uri,
                    right.occurrence.span.start,
                    right.occurrence.span.end,
                ))
        });
        index.test_symbols.sort_by(|left, right| {
            (&left.name, &left.uri, left.span.start).cmp(&(
                &right.name,
                &right.uri,
                right.span.start,
            ))
        });
        self
    }

    pub(crate) fn graph_for(&self, uri: &str) -> Option<&str> {
        self.documents.get(uri)?.graphs.first().map(String::as_str)
    }

    pub(crate) fn composed_presentation(&self, uri: &str) -> Option<&ComposedSourcePresentation> {
        self.composed_presentations.get(uri)
    }

    pub(crate) fn diagnostic_groups(
        &self,
        uri: &str,
    ) -> Option<&[Vec<doriac::diagnostics::Diagnostic>]> {
        self.diagnostic_groups.get(uri).map(Vec::as_slice)
    }

    pub(crate) fn add_document(&mut self, graph: &str, uri: &str, snapshot: &AnalysisSnapshot) {
        self.composed_presentations
            .entry(uri.to_string())
            .or_default()
            .add(snapshot);
        self.diagnostic_groups
            .entry(uri.to_string())
            .or_default()
            .push(snapshot.diagnostics().to_vec());
        // SourceIds and contract origins belong to an analysis graph, not a URI.
        self.contracts
            .entry(graph.to_string())
            .or_insert_with(|| snapshot.contracts().clone());
        self.composition_origins
            .entry(graph.to_string())
            .or_insert_with(|| snapshot.composition_origins().to_vec());
        self.composition_obligations
            .entry(graph.to_string())
            .or_insert_with(|| snapshot.composition_obligations().to_vec());
        self.composition_rename
            .entry(graph.to_string())
            .or_insert_with(|| snapshot.composition_rename().clone());
        self.source_uris
            .insert((graph.to_string(), snapshot.source_id()), uri.to_string());
        self.accessor_declarations
            .extend(snapshot.property_accessors.declarations.iter().map(
                |(declaration, selection)| {
                    ((graph.to_string(), declaration.authored()), *selection)
                },
            ));
        self.accessor_references
            .extend(snapshot.property_accessors.references.iter().map(
                |(reference, declarations)| ((graph.to_string(), *reference), declarations.clone()),
            ));
        self.add_graph_members(graph, uri, snapshot);
        if let Some(document) = self.documents.get_mut(uri) {
            if !document.graphs.iter().any(|known| known == graph) {
                document.graphs.push(graph.to_string());
            }
            return;
        }
        let facts = snapshot.global_symbols();
        let package = snapshot.compilation_context().package.clone();
        let mut summary = DocumentSummary {
            graphs: vec![graph.to_string()],
            package: package.clone(),
            edition: snapshot.compilation_context().edition,
            namespace: facts.namespace.clone(),
            visible_packages: snapshot.visible_packages(),
            declarations: Vec::new(),
            imports: Vec::new(),
            compiler_known: Vec::new(),
        };

        for suite in snapshot
            .test_semantics()
            .suites
            .iter()
            .filter(|suite| suite.call_name_span.source == snapshot.source_id())
        {
            self.test_symbols.push(IndexedTestSymbol {
                name: format!("{} :: {}", suite.package.display_name(), suite.display_name),
                uri: uri.to_string(),
                span: suite.call_name_span,
                suite: true,
            });
        }
        for test in snapshot
            .test_semantics()
            .tests
            .iter()
            .filter(|test| test.call_name_span.source == snapshot.source_id())
        {
            self.test_symbols.push(IndexedTestSymbol {
                name: format!("{} :: {}", test.package.display_name(), test.display_name),
                uri: uri.to_string(),
                span: test.call_name_span,
                suite: false,
            });
        }

        for declaration in &facts.declarations {
            *self
                .declaration_counts
                .entry(declaration.id.clone())
                .or_default() += 1;
            self.symbol_kinds
                .entry(declaration.id.clone())
                .or_insert(declaration.kind);
            self.symbol_access
                .entry(declaration.id.clone())
                .or_insert(declaration.access);
            summary.declarations.push((
                declaration.id.clone(),
                declaration.source_name.clone(),
                declaration.kind,
            ));
            if let Some(hover) = snapshot.hover_at_offset(declaration.name_span.start) {
                self.declaration_hovers
                    .entry(declaration.id.clone())
                    .or_insert(hover.markdown);
            }
            if let Some(link) = snapshot
                .implied_link_names()
                .iter()
                .find(|link| link.name_span == declaration.name_span)
            {
                self.implied_link_names
                    .insert(declaration.id.clone(), link.clone());
            }
            self.occurrences.push(IndexedOccurrence {
                uri: uri.to_string(),
                span: declaration.name_span,
                symbol: declaration.id.clone(),
                role: IndexedRole::Declaration,
                source_spelling: declaration.source_name.clone(),
                alias: None,
                global_role: None,
            });
        }

        for known in &facts.compiler_known {
            self.symbol_kinds
                .entry(known.id.clone())
                .or_insert(known.kind);
            summary
                .compiler_known
                .push((known.source_name.clone(), known.id.clone(), known.kind));
        }

        let imports = import_targets(facts);

        for (import, target) in &imports {
            summary
                .imports
                .push((import.alias.clone(), import.target.clone(), target.clone()));
            let Some(target) = target else {
                continue;
            };
            let explicit = !span_contains(import.target_span, import.alias_span);
            if explicit {
                self.occurrences.push(IndexedOccurrence {
                    uri: uri.to_string(),
                    span: import.alias_span,
                    symbol: target.clone(),
                    role: IndexedRole::AliasDeclaration,
                    source_spelling: import.alias.clone(),
                    alias: Some(AliasIdentity {
                        uri: uri.to_string(),
                        target: target.clone(),
                        alias: import.alias.clone(),
                    }),
                    global_role: None,
                });
            } else {
                self.implicit_imports.insert(target.clone());
            }
        }

        for reference in &facts.references {
            let alias = if reference.role == GlobalReferenceRole::ImportTarget {
                None
            } else {
                reference.import_alias.as_ref().map(|alias| AliasIdentity {
                    uri: uri.to_string(),
                    target: reference.symbol_id.clone(),
                    alias: alias.clone(),
                })
            };
            self.occurrences.push(IndexedOccurrence {
                uri: uri.to_string(),
                span: reference.source_span,
                symbol: reference.symbol_id.clone(),
                role: if reference.role == GlobalReferenceRole::ImportTarget {
                    IndexedRole::ImportTarget
                } else if alias.is_some() {
                    IndexedRole::AliasUse
                } else {
                    IndexedRole::Reference
                },
                source_spelling: reference.source_spelling.clone(),
                alias,
                global_role: Some(reference.role),
            });
        }

        for schema in &snapshot.attribute_info().schemas {
            self.attribute_schemas
                .entry(schema.identity.clone())
                .or_insert_with(|| schema.clone());
        }
        self.attribute_parameter_occurrences.extend(
            snapshot
                .attribute_parameter_occurrences()
                .iter()
                .map(|occurrence| IndexedAttributeParameterOccurrence {
                    uri: uri.to_string(),
                    span: occurrence.span,
                    identity: occurrence.identity.clone(),
                    name: occurrence.name.clone(),
                    declaration: occurrence.declaration,
                    spelling: occurrence.spelling,
                }),
        );
        if !facts.unresolved.is_empty() {
            self.incomplete_packages.insert(package);
        }

        self.documents.insert(uri.to_string(), summary);
    }

    fn add_graph_members(&mut self, graph: &str, uri: &str, snapshot: &AnalysisSnapshot) {
        self.member_occurrences
            .extend(
                snapshot
                    .member_occurrences()
                    .iter()
                    .cloned()
                    .map(|occurrence| IndexedMemberOccurrence {
                        graph: graph.to_string(),
                        uri: uri.to_string(),
                        occurrence,
                    }),
            );
        self.parameter_occurrences
            .extend(snapshot.parameter_occurrences().iter().map(|occurrence| {
                IndexedParameterOccurrence {
                    graph: graph.to_string(),
                    uri: uri.to_string(),
                    occurrence: *occurrence,
                }
            }));
        for parent in snapshot.member_parents() {
            self.member_parents
                .entry(graph.to_string())
                .or_default()
                .entry(parent.child.clone())
                .or_insert_with(|| parent.parent.clone());
        }
        for class in snapshot.hierarchy_classes() {
            self.hierarchy_classes
                .entry(graph.to_string())
                .or_default()
                .entry(class.identity.clone())
                .or_insert_with(|| IndexedHierarchyClass {
                    uri: uri.to_string(),
                    class: class.clone(),
                });
        }
        self.hierarchy_members
            .extend(snapshot.hierarchy_members().iter().cloned().map(|member| {
                IndexedHierarchyMember {
                    graph: graph.to_string(),
                    member,
                }
            }));
    }

    pub(crate) fn target_at(&self, uri: &str, offset: usize) -> Option<SymbolTarget> {
        if let Some(occurrence) = self
            .attribute_parameter_occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.uri == uri && span_contains_offset(occurrence.span, offset)
            })
            .min_by_key(|occurrence| occurrence.span.end.saturating_sub(occurrence.span.start))
        {
            return Some(SymbolTarget::AttributeParameter(
                occurrence.identity.clone(),
            ));
        }
        if let Some(occurrence) = self.member_occurrence_at(uri, offset) {
            return Some(SymbolTarget::Member(MemberTarget {
                graph: occurrence.graph.clone(),
                identity: self
                    .resolved_member_identity(&occurrence.graph, &occurrence.occurrence.identity),
                exact_declaration: occurrence.occurrence.exact_declaration,
                virtual_root: occurrence.occurrence.virtual_root,
            }));
        }
        let occurrence = self
            .occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.uri == uri && span_contains_offset(occurrence.span, offset)
            })
            .min_by_key(|occurrence| {
                (
                    occurrence.span.end.saturating_sub(occurrence.span.start),
                    !matches!(
                        occurrence.role,
                        IndexedRole::AliasDeclaration | IndexedRole::AliasUse
                    ),
                )
            })?;
        if occurrence.global_role == Some(GlobalReferenceRole::AttributeClass) {
            return Some(SymbolTarget::Canonical(occurrence.symbol.clone()));
        }
        occurrence
            .alias
            .clone()
            .map(SymbolTarget::Alias)
            .or_else(|| Some(SymbolTarget::Canonical(occurrence.symbol.clone())))
    }

    fn member_occurrence_at(&self, uri: &str, offset: usize) -> Option<&IndexedMemberOccurrence> {
        self.member_occurrences
            .iter()
            .filter(|candidate| {
                candidate.uri == uri && span_contains_offset(candidate.occurrence.span, offset)
            })
            .min_by_key(|candidate| {
                candidate
                    .occurrence
                    .span
                    .end
                    .saturating_sub(candidate.occurrence.span.start)
            })
    }

    fn resolved_member_identity(&self, graph: &str, identity: &MemberIdentity) -> MemberIdentity {
        let mut resolved = identity.clone();
        let mut owner = identity.owner.clone();
        let mut visited = HashSet::new();
        while visited.insert(owner.clone()) {
            let candidate = MemberIdentity {
                owner: owner.clone(),
                name: identity.name.clone(),
                kind: identity.kind,
            };
            if self.member_occurrences.iter().any(|occurrence| {
                occurrence.graph == graph
                    && occurrence.occurrence.declaration
                    && occurrence.occurrence.identity == candidate
            }) {
                return candidate;
            }
            let Some(parent) = self
                .member_parents
                .get(graph)
                .and_then(|parents| parents.get(&owner))
            else {
                break;
            };
            owner = parent.clone();
            resolved.owner = owner.clone();
        }
        resolved
    }

    fn member_occurrence_matches_target(
        &self,
        occurrence: &IndexedMemberOccurrence,
        target: &MemberTarget,
    ) -> bool {
        if let Some(root) = target.virtual_root {
            return occurrence.occurrence.virtual_root.is_some_and(|candidate| {
                self.same_declaration(&occurrence.graph, candidate, &target.graph, root)
            });
        }
        if let Some(declaration) = target.exact_declaration {
            if declaration != declaration.authored() {
                return occurrence
                    .occurrence
                    .exact_declaration
                    .is_some_and(|candidate| {
                        self.same_declaration(
                            &occurrence.graph,
                            candidate,
                            &target.graph,
                            declaration,
                        )
                    });
            }
            return occurrence
                .occurrence
                .exact_declaration
                .is_some_and(|candidate| {
                    self.same_declaration(&occurrence.graph, candidate, &target.graph, declaration)
                })
                || (!occurrence.occurrence.declaration
                    && self.resolved_member_identity(
                        &occurrence.graph,
                        &occurrence.occurrence.identity,
                    ) == target.identity);
        }
        self.resolved_member_identity(&occurrence.graph, &occurrence.occurrence.identity)
            == target.identity
    }

    fn same_declaration(
        &self,
        left_graph: &str,
        left: Span,
        right_graph: &str,
        right: Span,
    ) -> bool {
        // Expansion identities are graph-local, even when authored locations coincide.
        if left != left.authored() || right != right.authored() {
            return left_graph == right_graph && left == right;
        }
        left.start == right.start
            && left.end == right.end
            && self
                .source_uris
                .get(&(left_graph.to_string(), left.source))
                .is_some_and(|uri| {
                    self.source_uris
                        .get(&(right_graph.to_string(), right.source))
                        == Some(uri)
                })
    }

    pub(crate) fn references(
        &self,
        target: &SymbolTarget,
        include_declaration: bool,
    ) -> Vec<IndexedLocation> {
        if let SymbolTarget::AttributeParameter(identity) = target {
            return self
                .attribute_parameter_occurrences
                .iter()
                .filter(|occurrence| {
                    occurrence.identity == *identity
                        && (include_declaration || !occurrence.declaration)
                })
                .map(|occurrence| IndexedLocation {
                    uri: occurrence.uri.clone(),
                    span: occurrence.span,
                })
                .collect();
        }
        if let SymbolTarget::Member(target) = target {
            return unique_locations(
                self.member_occurrences
                    .iter()
                    .filter(|candidate| {
                        self.member_occurrence_matches_target(candidate, target)
                            && (include_declaration || !candidate.occurrence.declaration)
                    })
                    .map(|candidate| IndexedLocation {
                        uri: candidate.uri.clone(),
                        span: candidate.occurrence.span,
                    })
                    .collect(),
            );
        }
        self.occurrences
            .iter()
            .filter(|occurrence| match target {
                SymbolTarget::Canonical(symbol) => {
                    occurrence.symbol == *symbol
                        && occurrence.role != IndexedRole::AliasDeclaration
                        && (include_declaration || occurrence.role != IndexedRole::Declaration)
                }
                SymbolTarget::Alias(alias) => {
                    occurrence.alias.as_ref() == Some(alias)
                        && (include_declaration || occurrence.role != IndexedRole::AliasDeclaration)
                }
                SymbolTarget::AttributeParameter(_) => false,
                SymbolTarget::Member(_) => false,
            })
            .map(|occurrence| IndexedLocation {
                uri: occurrence.uri.clone(),
                span: occurrence.span,
            })
            .collect()
    }

    fn contract_location(&self, graph: &str, declaration: Span) -> Option<IndexedLocation> {
        if let Some(origin) = self.composition_origin(graph, declaration) {
            return self.source_location(graph, origin.alias.unwrap_or(origin.authored_name));
        }
        if let Some(member) = self.member_occurrences.iter().find(|member| {
            member.graph == graph
                && member.occurrence.declaration
                && member.occurrence.exact_declaration == Some(declaration)
        }) {
            return Some(IndexedLocation {
                uri: member.uri.clone(),
                span: member.occurrence.span,
            });
        }
        let uri = self
            .source_uris
            .get(&(graph.to_string(), declaration.source))?;
        let occurrence = self.occurrences.iter().find(|occurrence| {
            occurrence.uri == *uri
                && occurrence.role == IndexedRole::Declaration
                && occurrence.span.start >= declaration.start
                && occurrence.span.end <= declaration.end
        })?;
        Some(indexed_location(occurrence))
    }

    fn source_location(&self, graph: &str, span: Span) -> Option<IndexedLocation> {
        Some(IndexedLocation {
            uri: self
                .source_uris
                .get(&(graph.to_string(), span.source))?
                .clone(),
            span: span.authored(),
        })
    }

    fn composition_origin(&self, graph: &str, declaration: Span) -> Option<&EffectiveMemberOrigin> {
        self.composition_origins
            .get(graph)?
            .iter()
            .find(|origin| origin.id == declaration.expansion)
    }

    fn composition_locations(
        &self,
        graph: &str,
        origin: &EffectiveMemberOrigin,
    ) -> Vec<IndexedLocation> {
        origin
            .alias
            .into_iter()
            .chain(std::iter::once(origin.authored_name))
            .chain(origin.paths.iter().flatten().copied())
            .filter_map(|span| self.source_location(graph, span))
            .collect()
    }

    pub(crate) fn contract_definitions(
        &self,
        uri: &str,
        offset: usize,
    ) -> Option<Vec<IndexedLocation>> {
        let mut locations = None;
        for graph in &self.documents.get(uri)?.graphs {
            if let Some(found) = self.contract_definitions_in_graph(graph, uri, offset) {
                locations.get_or_insert_with(Vec::new).extend(found);
            }
        }
        locations.map(unique_locations)
    }

    pub(crate) fn property_accessor_definitions(
        &self,
        uri: &str,
        offset: usize,
    ) -> Option<Vec<IndexedLocation>> {
        let mut locations = None;
        for graph in &self.documents.get(uri)?.graphs {
            for ((reference_graph, reference), declarations) in &self.accessor_references {
                if reference_graph != graph
                    || !span_contains_offset(*reference, offset)
                    || self
                        .source_uris
                        .get(&(graph.clone(), reference.source))
                        .map(String::as_str)
                        != Some(uri)
                {
                    continue;
                }
                for declaration in declarations {
                    if let Some(selection) = self
                        .accessor_declarations
                        .get(&(graph.clone(), declaration.authored()))
                    {
                        if let Some(location) = self.source_location(graph, *selection) {
                            locations.get_or_insert_with(Vec::new).push(location);
                        }
                    }
                }
            }
        }
        locations.map(unique_locations)
    }

    fn contract_definitions_in_graph(
        &self,
        graph: &String,
        uri: &str,
        offset: usize,
    ) -> Option<Vec<IndexedLocation>> {
        let mut locations = None;
        if let Some(facts) = self.contracts.get(graph) {
            for reference in facts.member_references.iter().filter(|reference| {
                self.source_uris
                    .get(&(graph.clone(), reference.span.source))
                    .is_some_and(|source| source == uri)
                    && span_contains_offset(reference.span, offset)
            }) {
                let locations = locations.get_or_insert_with(Vec::new);
                for declaration in &reference.origins {
                    if let Some(origin) = self.composition_origin(graph, *declaration) {
                        locations.extend(self.composition_locations(graph, origin));
                    } else {
                        locations.extend(self.contract_location(graph, *declaration));
                    }
                }
            }
        }
        for member in self.member_occurrences.iter().filter(|member| {
            member.graph == *graph
                && member.uri == uri
                && span_contains_offset(member.occurrence.span, offset)
        }) {
            if let Some(origin) = member
                .occurrence
                .exact_declaration
                .and_then(|span| self.composition_origin(graph, span))
            {
                locations
                    .get_or_insert_with(Vec::new)
                    .extend(self.composition_locations(graph, origin));
            }
        }
        for origin in self.composition_origins.get(graph).into_iter().flatten() {
            if origin.alias.is_some_and(|span| {
                self.source_uris
                    .get(&(graph.clone(), span.source))
                    .is_some_and(|source| source == uri)
                    && span_contains_offset(span, offset)
            }) {
                locations
                    .get_or_insert_with(Vec::new)
                    .extend(self.composition_locations(graph, origin));
            }
        }
        locations
    }

    pub(crate) fn contract_references(
        &self,
        uri: &str,
        offset: usize,
        include_declaration: bool,
    ) -> Option<Vec<IndexedLocation>> {
        let mut locations = None;
        for graph in &self.documents.get(uri)?.graphs {
            if let Some(found) =
                self.contract_references_in_graph(graph, uri, offset, include_declaration)
            {
                locations.get_or_insert_with(Vec::new).extend(found);
            }
        }
        locations.map(unique_locations)
    }

    fn contract_references_in_graph(
        &self,
        graph: &String,
        uri: &str,
        offset: usize,
        include_declaration: bool,
    ) -> Option<Vec<IndexedLocation>> {
        let facts = self.contracts.get(graph)?;
        let mut declarations = facts
            .member_references
            .iter()
            .filter(|reference| {
                self.source_uris
                    .get(&(graph.clone(), reference.span.source))
                    .is_some_and(|source| source == uri)
                    && span_contains_offset(reference.span, offset)
            })
            .flat_map(|reference| reference.origins.iter().copied())
            .collect::<HashSet<_>>();
        if let Some(selected) = self
            .member_occurrences
            .iter()
            .find(|member| {
                member.graph == *graph
                    && member.uri == uri
                    && span_contains_offset(member.occurrence.span, offset)
            })
            .and_then(|member| member.occurrence.exact_declaration)
        {
            declarations.insert(selected);
        }
        let mut is_contract = false;
        loop {
            let before = declarations.len();
            for requirement in facts
                .interfaces
                .iter()
                .flat_map(|interface| &interface.requirements)
            {
                if requirement
                    .origins
                    .iter()
                    .any(|origin| declarations.contains(&origin.declaration))
                {
                    is_contract = true;
                    declarations
                        .extend(requirement.origins.iter().map(|origin| origin.declaration));
                }
            }
            for implementation in facts
                .conformances
                .iter()
                .filter(|fact| {
                    fact.status == doriac::semantics::contracts::ConformanceStatus::Checked
                })
                .flat_map(|fact| &fact.implementations)
            {
                if implementation
                    .implementation
                    .is_some_and(|span| declarations.contains(&span))
                    || implementation
                        .requirement_origins
                        .iter()
                        .any(|origin| declarations.contains(&origin.declaration))
                {
                    is_contract = true;
                    declarations.extend(implementation.implementation);
                    declarations.extend(
                        implementation
                            .requirement_origins
                            .iter()
                            .map(|origin| origin.declaration),
                    );
                }
            }
            if before == declarations.len() {
                break;
            }
        }
        if !is_contract && !self.contract_rename_requires_family_in_graph(graph, uri, offset) {
            return None;
        }
        let mut locations = self
            .member_occurrences
            .iter()
            .filter(|member| {
                member.graph == *graph
                    && member
                        .occurrence
                        .exact_declaration
                        .is_some_and(|span| declarations.contains(&span))
                    && (include_declaration || !member.occurrence.declaration)
            })
            .map(|member| IndexedLocation {
                uri: member.uri.clone(),
                span: member.occurrence.span,
            })
            .collect::<Vec<_>>();
        locations.extend(
            facts
                .member_references
                .iter()
                .filter(|reference| {
                    reference
                        .origins
                        .iter()
                        .any(|span| declarations.contains(span))
                })
                .filter_map(|reference| {
                    Some(IndexedLocation {
                        uri: self
                            .source_uris
                            .get(&(graph.clone(), reference.span.source))?
                            .clone(),
                        span: reference.span,
                    })
                }),
        );
        Some(locations)
    }

    pub(crate) fn contract_implementations(
        &self,
        uri: &str,
        offset: usize,
    ) -> Vec<IndexedLocation> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        unique_locations(
            document
                .graphs
                .iter()
                .flat_map(|graph| self.contract_implementations_in_graph(graph, uri, offset))
                .collect(),
        )
    }

    fn contract_implementations_in_graph(
        &self,
        graph: &String,
        uri: &str,
        offset: usize,
    ) -> Vec<IndexedLocation> {
        let Some(facts) = self.contracts.get(graph) else {
            return Vec::new();
        };
        let matches = |span: Span| {
            self.source_uris
                .get(&(graph.clone(), span.source))
                .is_some_and(|source| source == uri)
                && span_contains_offset(span, offset)
        };
        let mut origins = facts
            .member_references
            .iter()
            .filter(|reference| matches(reference.span))
            .flat_map(|reference| reference.origins.iter().copied())
            .collect::<HashSet<_>>();
        origins.extend(
            self.member_occurrences
                .iter()
                .filter(|member| {
                    member.graph == *graph
                        && member.uri == uri
                        && span_contains_offset(member.occurrence.span, offset)
                })
                .filter_map(|member| member.occurrence.exact_declaration),
        );
        let interface = facts
            .interfaces
            .iter()
            .find(|interface| matches(interface.name_span));
        let mut locations = Vec::new();
        for obligation in self
            .composition_obligations
            .get(graph)
            .into_iter()
            .flatten()
        {
            if obligation.failures.is_empty()
                && (matches(obligation.origin.authored_name)
                    || origins.contains(&obligation.requirement.span)
                    || origins.contains(&obligation.origin.authored_declaration))
            {
                if let Some(location) = obligation
                    .implementation
                    .and_then(|span| self.contract_location(graph, span))
                {
                    locations.push(location);
                }
            }
        }
        for conformance in &facts.conformances {
            if conformance.status != doriac::semantics::contracts::ConformanceStatus::Checked {
                continue;
            }
            if interface.is_some_and(|interface| interface.name == conformance.interface.name) {
                if let doriac::types::ResolvedType::Class(class) = &conformance.implementing_type {
                    locations.extend(
                        self.occurrences
                            .iter()
                            .filter(|occurrence| {
                                occurrence.role == IndexedRole::Declaration
                                    && occurrence.symbol.qualified_name == class.name
                                    && self
                                        .documents
                                        .get(&occurrence.uri)
                                        .is_some_and(|document| document.graphs.contains(graph))
                            })
                            .map(indexed_location),
                    );
                }
                continue;
            }
            for implementation in &conformance.implementations {
                if implementation
                    .requirement_origins
                    .iter()
                    .any(|origin| origins.contains(&origin.declaration))
                {
                    if let Some(location) = implementation
                        .implementation
                        .and_then(|span| self.contract_location(graph, span))
                    {
                        locations.push(location);
                    }
                }
            }
        }
        locations
    }

    fn source_location_key(&self, graph: &str, span: Span) -> Option<(String, usize, usize)> {
        self.source_location(graph, span)
            .map(|location| (location.uri, location.span.start, location.span.end))
    }

    /// The places that name the parameter at `offset`, or the parameter that
    /// declares the property there.
    pub(crate) fn parameter_locations(
        &self,
        uri: &str,
        offset: usize,
    ) -> Option<ParameterLocations> {
        let at = |uri: &str, matches: &dyn Fn(&ParameterOccurrence) -> bool| {
            self.parameter_occurrences.iter().find_map(|candidate| {
                (candidate.uri == uri && matches(&candidate.occurrence))
                    .then(|| {
                        let callable = self
                            .source_location_key(&candidate.graph, candidate.occurrence.callable)?;
                        Some((callable, candidate.occurrence.parameter))
                    })
                    .flatten()
            })
        };
        let (callable, parameter) = at(uri, &|occurrence| {
            span_contains_offset(occurrence.span, offset)
        })
        .or_else(|| {
            let declaration = self.definition(uri, offset)?;
            at(&declaration.uri, &|occurrence| {
                occurrence.role == ParameterRole::Declaration
                    && occurrence.span.start == declaration.span.start
                    && occurrence.span.end == declaration.span.end
            })
        })?;
        let (family, fixed) = self.callable_family(callable);
        let mut locations = ParameterLocations {
            fixed,
            ..ParameterLocations::default()
        };
        for candidate in &self.parameter_occurrences {
            let occurrence = &candidate.occurrence;
            if occurrence.parameter != parameter
                || !self
                    .source_location_key(&candidate.graph, occurrence.callable)
                    .is_some_and(|key| family.contains(&key))
            {
                continue;
            }
            // The property and every constructor that overrides it keep one name.
            locations.fixed |= occurrence.role == ParameterRole::InheritedProperty;
            match occurrence.role {
                ParameterRole::Declaration | ParameterRole::InheritedProperty => {
                    &mut locations.declarations
                }
                ParameterRole::Use => &mut locations.uses,
                ParameterRole::Label => &mut locations.labels,
            }
            .push(IndexedLocation {
                uri: candidate.uri.clone(),
                span: occurrence.span,
            });
        }
        locations.declarations = unique_locations(locations.declarations);
        locations.uses = unique_locations(locations.uses);
        locations.labels = unique_locations(locations.labels);
        Some(locations)
    }

    /// The callables that must keep the parameter names of the one at
    /// `callable`, and whether one of them has no source in the project.
    fn callable_family(&self, callable: LocationKey) -> (HashSet<LocationKey>, bool) {
        let mut relations = Vec::new();
        for member in &self.hierarchy_members {
            if let Some(root) = member.member.virtual_root {
                relations.push((member.graph.as_str(), vec![member.member.declaration, root]));
            }
        }
        for (graph, facts) in &self.contracts {
            for requirement in facts
                .interfaces
                .iter()
                .flat_map(|interface| &interface.requirements)
            {
                let origins = requirement.origins.iter().map(|origin| origin.declaration);
                relations.push((graph, origins.collect()));
            }
            for implementation in facts
                .conformances
                .iter()
                .flat_map(|conformance| &conformance.implementations)
            {
                let origins = implementation
                    .requirement_origins
                    .iter()
                    .map(|origin| origin.declaration)
                    .chain(implementation.implementation);
                relations.push((graph, origins.collect()));
            }
        }
        for (graph, obligations) in &self.composition_obligations {
            for obligation in obligations {
                let declarations = [obligation.origin.authored_declaration]
                    .into_iter()
                    .chain(obligation.implementation);
                relations.push((graph, declarations.collect()));
            }
        }
        let relations = relations
            .into_iter()
            .map(|(graph, declarations)| {
                declarations
                    .into_iter()
                    .map(|declaration| self.source_location_key(graph, declaration.authored()))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let mut family = HashSet::from([callable]);
        let mut fixed = false;
        loop {
            let before = family.len();
            for relation in &relations {
                if relation
                    .iter()
                    .flatten()
                    .any(|declaration| family.contains(declaration))
                {
                    fixed |= relation.iter().any(Option::is_none);
                    family.extend(relation.iter().flatten().cloned());
                }
            }
            if family.len() == before {
                return (family, fixed);
            }
        }
    }

    fn composition_targets_at(&self, uri: &str, offset: usize) -> Vec<(&str, &MemberRenameTarget)> {
        let mut selected = Vec::new();
        let Some(document) = self.documents.get(uri) else {
            return selected;
        };
        for graph in &document.graphs {
            if !self
                .contracts
                .get(graph)
                .is_some_and(|facts| !facts.traits.is_empty())
            {
                continue;
            }
            let Some(facts) = self.composition_rename.get(graph) else {
                continue;
            };
            for target in &facts.targets {
                if std::iter::once(&target.name_span)
                    .chain(&target.references)
                    .any(|span| {
                        self.source_location(graph, *span).is_some_and(|location| {
                            location.uri == uri && span_contains_offset(location.span, offset)
                        })
                    })
                {
                    selected.push((graph.as_str(), target));
                }
            }
        }
        selected
    }

    fn composition_rename_targets(
        &self,
        uri: &str,
        offset: usize,
    ) -> Result<Option<Vec<(&str, &MemberRenameTarget)>>, ()> {
        let selected = self
            .composition_targets_at(uri, offset)
            .into_iter()
            .map(|(graph, target)| self.source_location_key(graph, target.name_span).ok_or(()))
            .collect::<Result<HashSet<_>, _>>()?;
        if selected.is_empty() {
            return Ok(None);
        }
        if selected.len() != 1 {
            return Err(());
        }
        let selected = selected.into_iter().next().ok_or(())?;
        let owner = self.documents.get(&selected.0).ok_or(())?;
        if self.incomplete_packages.contains(&owner.package) {
            return Err(());
        }
        // The same authored declaration can participate in several analyzed
        // graphs. Require agreement in all of them before collecting edits.
        let mut targets = Vec::new();
        for graph in &owner.graphs {
            let facts = self.composition_rename.get(graph).ok_or(())?;
            let mut matches = facts.targets.iter().filter(|target| {
                self.source_location_key(graph, target.name_span).as_ref() == Some(&selected)
            });
            let target = matches.next().ok_or(())?;
            if matches.next().is_some() || target.refusal.is_some() {
                return Err(());
            }
            targets.push((graph.as_str(), target));
        }
        Ok(Some(targets))
    }

    pub(crate) fn composition_references(
        &self,
        uri: &str,
        offset: usize,
        include_declaration: bool,
    ) -> Option<Vec<IndexedLocation>> {
        let selected = self
            .composition_targets_at(uri, offset)
            .into_iter()
            .filter_map(|(graph, target)| self.source_location_key(graph, target.name_span))
            .collect::<HashSet<_>>();
        if selected.is_empty() {
            return None;
        }
        // Read-only lookup returns every known context, even when the compiler
        // cannot prove a complete, unambiguous edit across all package graphs.
        let mut locations = Vec::new();
        for (graph, facts) in &self.composition_rename {
            for target in &facts.targets {
                if !self
                    .source_location_key(graph, target.name_span)
                    .is_some_and(|key| selected.contains(&key))
                {
                    continue;
                }
                locations.extend(
                    target
                        .references
                        .iter()
                        .chain(include_declaration.then_some(&target.name_span))
                        .filter_map(|span| self.source_location(graph, *span)),
                );
            }
        }
        locations.extend(
            self.contract_references(uri, offset, include_declaration)
                .unwrap_or_default(),
        );
        if let Some(target @ SymbolTarget::Member(_)) = self.target_at(uri, offset) {
            locations.extend(self.references(&target, include_declaration));
        }
        Some(unique_locations(locations))
    }

    pub(crate) fn composition_rename_edits(
        &self,
        uri: &str,
        offset: usize,
        new_name: &str,
    ) -> Result<Option<Vec<IndexedEdit>>, ()> {
        let Some(targets) = self.composition_rename_targets(uri, offset)? else {
            return Ok(None);
        };
        if !is_identifier(new_name) {
            return Err(());
        }
        let mut edits = Vec::new();
        for (graph, target) in targets {
            if target.forbidden_names.iter().any(|name| name == new_name) {
                return Err(());
            }
            for span in std::iter::once(&target.name_span).chain(&target.references) {
                let location = self.source_location(graph, *span).ok_or(())?;
                edits.push(IndexedEdit {
                    uri: location.uri,
                    span: location.span,
                    replacement: new_name.to_owned(),
                });
            }
        }
        Ok(Some(edits))
    }

    pub(crate) fn contract_rename_requires_family(&self, uri: &str, offset: usize) -> bool {
        let Some(document) = self.documents.get(uri) else {
            return false;
        };
        document
            .graphs
            .iter()
            .any(|graph| self.contract_rename_requires_family_in_graph(graph, uri, offset))
    }

    /// Whether something other than its declaration gives the member its name.
    fn member_name_is_fixed(&self, graph: &str, identity: &MemberIdentity) -> bool {
        match identity.kind {
            MemberKind::Method => matches!(identity.name.as_str(), "__construct" | "__destruct"),
            MemberKind::Property => {
                let identity = self.resolved_member_identity(graph, identity);
                self.property_is_overridden(graph, &identity)
                    || self.property_is_required(graph, &identity)
            }
            _ => false,
        }
    }

    /// Whether another property overrides this one, or this one overrides
    /// another. Every property of such a family keeps one name.
    fn property_is_overridden(&self, graph: &str, identity: &MemberIdentity) -> bool {
        self.hierarchy_members.iter().any(|candidate| {
            let member = &candidate.member;
            candidate.graph == graph
                && member.kind == MemberKind::Property
                && member.name == identity.name
                && member.is_override
                && self
                    .class_chain(graph, &member.owner)
                    .contains(&&identity.owner)
        })
    }

    /// Whether the property is an interface's requirement, or an interface
    /// requires it of its class or of a class that inherits it.
    fn property_is_required(&self, graph: &str, identity: &MemberIdentity) -> bool {
        let Some(facts) = self.contracts.get(graph) else {
            return false;
        };
        if facts
            .interfaces
            .iter()
            .any(|interface| interface.name == identity.owner.qualified_name)
        {
            return true;
        }
        facts.conformances.iter().any(|conformance| {
            let doriac::types::ResolvedType::Class(class) = &conformance.implementing_type else {
                return false;
            };
            let required = facts.interface_specializations.iter().any(|interface| {
                interface.specialization == conformance.interface
                    && (interface.requirements.iter().any(|requirement| {
                        requirement.accessor.is_some() && requirement.name == identity.name
                    }) || identity.name == "message"
                        && interface
                            .ancestors
                            .iter()
                            .any(|ancestor| ancestor.name == "Error"))
            });
            // The compiler checks the message of an error itself, so `Error`
            // lists no requirement for it.
            let message = identity.name == "message" && conformance.interface.name == "Error";
            (required || message)
                && (class.name == identity.owner.qualified_name
                    || self.member_parents.get(graph).is_some_and(|parents| {
                        parents
                            .keys()
                            .filter(|child| child.qualified_name == class.name)
                            .any(|child| self.class_chain(graph, child).contains(&&identity.owner))
                    }))
        })
    }

    /// The class and the classes it extends, nearest first.
    fn class_chain<'a>(
        &'a self,
        graph: &str,
        class: &'a GlobalSymbolId,
    ) -> Vec<&'a GlobalSymbolId> {
        let parents = self.member_parents.get(graph);
        let mut chain = Vec::new();
        let mut next = Some(class);
        while let Some(class) = next.filter(|class| !chain.contains(class)) {
            chain.push(class);
            next = parents.and_then(|parents| parents.get(class));
        }
        chain
    }

    fn contract_rename_requires_family_in_graph(
        &self,
        graph: &String,
        uri: &str,
        offset: usize,
    ) -> bool {
        let Some(facts) = self.contracts.get(graph) else {
            return false;
        };
        let member = self.member_occurrences.iter().find(|member| {
            member.graph == *graph
                && member.uri == uri
                && span_contains_offset(member.occurrence.span, offset)
        });
        let selected = member.and_then(|member| member.occurrence.exact_declaration);
        member.is_some_and(|member| self.member_name_is_fixed(graph, &member.occurrence.identity))
            || self
                .contract_definitions_in_graph(graph, uri, offset)
                .is_some()
            || selected.is_some_and(|selected| {
                facts
                    .interfaces
                    .iter()
                    .flat_map(|interface| &interface.requirements)
                    .flat_map(|requirement| &requirement.origins)
                    .any(|origin| origin.declaration == selected)
                    || facts
                        .conformances
                        .iter()
                        .flat_map(|conformance| &conformance.implementations)
                        .any(|implementation| implementation.implementation == Some(selected))
                    || facts.traits.iter().any(|declaration| {
                        declaration.declaration.source == selected.source
                            && selected.start >= declaration.declaration.start
                            && selected.end <= declaration.declaration.end
                    })
            })
    }

    pub(crate) fn definition(&self, uri: &str, offset: usize) -> Option<IndexedLocation> {
        if let Some(SymbolTarget::Member(target)) = self.target_at(uri, offset) {
            if let Some(declaration) = target.exact_declaration {
                return self
                    .member_occurrences
                    .iter()
                    .find(|candidate| {
                        candidate.occurrence.declaration
                            && candidate.graph == target.graph
                            && candidate.occurrence.exact_declaration == Some(declaration)
                    })
                    .map(|candidate| IndexedLocation {
                        uri: candidate.uri.clone(),
                        span: candidate.occurrence.span,
                    });
            }
            return self
                .member_occurrences
                .iter()
                .find(|candidate| {
                    candidate.occurrence.declaration
                        && candidate.occurrence.identity == target.identity
                })
                .map(|candidate| IndexedLocation {
                    uri: candidate.uri.clone(),
                    span: candidate.occurrence.span,
                });
        }
        if let Some(SymbolTarget::AttributeParameter(identity)) = self.target_at(uri, offset) {
            return self
                .attribute_parameter_occurrences
                .iter()
                .find(|candidate| candidate.identity == identity && candidate.declaration)
                .map(|candidate| IndexedLocation {
                    uri: candidate.uri.clone(),
                    span: candidate.span,
                });
        }
        let occurrence = self
            .occurrences
            .iter()
            .filter(|occurrence| {
                occurrence.uri == uri && span_contains_offset(occurrence.span, offset)
            })
            .min_by_key(|occurrence| occurrence.span.end.saturating_sub(occurrence.span.start))?;
        if occurrence.role == IndexedRole::AliasUse {
            let alias = occurrence.alias.as_ref()?;
            if occurrence.global_role == Some(GlobalReferenceRole::AttributeClass) {
                return self
                    .occurrences
                    .iter()
                    .find(|candidate| {
                        candidate.symbol == alias.target
                            && candidate.role == IndexedRole::Declaration
                    })
                    .map(indexed_location);
            }
            return self
                .occurrences
                .iter()
                .find(|candidate| {
                    candidate.role == IndexedRole::AliasDeclaration
                        && candidate.alias.as_ref() == Some(alias)
                })
                .or_else(|| {
                    self.occurrences.iter().find(|candidate| {
                        candidate.symbol == alias.target
                            && candidate.role == IndexedRole::Declaration
                    })
                })
                .map(indexed_location);
        }
        self.occurrences
            .iter()
            .find(|candidate| {
                candidate.symbol == occurrence.symbol && candidate.role == IndexedRole::Declaration
            })
            .map(indexed_location)
    }

    pub(crate) fn rename(&self, target: &SymbolTarget, new_name: &str) -> Option<Vec<IndexedEdit>> {
        if !is_identifier(new_name) {
            return None;
        }
        match target {
            SymbolTarget::Alias(alias) => {
                if !self.occurrences.iter().any(|occurrence| {
                    occurrence.alias.as_ref() == Some(alias)
                        && occurrence.role == IndexedRole::AliasDeclaration
                }) {
                    return None;
                }
                let edits = self
                    .occurrences
                    .iter()
                    .filter(|occurrence| occurrence.alias.as_ref() == Some(alias))
                    .map(|occurrence| IndexedEdit {
                        uri: occurrence.uri.clone(),
                        span: occurrence.span,
                        replacement: new_name.to_string(),
                    })
                    .collect::<Vec<_>>();
                (!edits.is_empty()).then_some(edits)
            }
            SymbolTarget::Canonical(symbol) => {
                let package = symbol_package(symbol)?;
                if self.declaration_counts.get(symbol) != Some(&1)
                    || self.implicit_imports.contains(symbol)
                    || self.incomplete_packages.contains(package)
                {
                    return None;
                }
                let mut edits = self
                    .occurrences
                    .iter()
                    .filter(|occurrence| occurrence.symbol == *symbol)
                    .filter_map(|occurrence| {
                        if matches!(
                            occurrence.role,
                            IndexedRole::AliasDeclaration | IndexedRole::AliasUse
                        ) {
                            return None;
                        }
                        let replacement = if occurrence.role == IndexedRole::Declaration {
                            new_name.to_string()
                        } else {
                            replace_final_segment(&occurrence.source_spelling, new_name)
                        };
                        Some(IndexedEdit {
                            uri: occurrence.uri.clone(),
                            span: occurrence.span,
                            replacement,
                        })
                    })
                    .collect::<Vec<_>>();
                // The function still binds the C symbol it was named after.
                if let Some(link) = self
                    .implied_link_names
                    .get(symbol)
                    .filter(|link| link.symbol != new_name)
                {
                    let declaration = self.occurrences.iter().find(|occurrence| {
                        occurrence.symbol == *symbol && occurrence.role == IndexedRole::Declaration
                    })?;
                    edits.push(IndexedEdit {
                        uri: declaration.uri.clone(),
                        span: link.insert_at,
                        replacement: link.attribute.clone(),
                    });
                }
                edits.sort_by(|left, right| {
                    (&left.uri, left.span.start, left.span.end).cmp(&(
                        &right.uri,
                        right.span.start,
                        right.span.end,
                    ))
                });
                edits.dedup_by(|left, right| {
                    left.uri == right.uri
                        && left.span.start == right.span.start
                        && left.span.end == right.span.end
                });
                (!edits.is_empty()).then_some(edits)
            }
            SymbolTarget::AttributeParameter(identity) => {
                let package = symbol_package(&identity.class)?;
                if self.declaration_counts.get(&identity.class) != Some(&1)
                    || self.incomplete_packages.contains(package)
                {
                    return None;
                }
                let mut edits = self
                    .attribute_parameter_occurrences
                    .iter()
                    .filter(|occurrence| occurrence.identity == *identity)
                    .map(|occurrence| IndexedEdit {
                        uri: occurrence.uri.clone(),
                        span: occurrence.span,
                        replacement: match occurrence.spelling {
                            AttributeParameterSpelling::Variable => format!("${new_name}"),
                            AttributeParameterSpelling::Label => new_name.to_string(),
                        },
                    })
                    .collect::<Vec<_>>();
                edits.sort_by(|left, right| {
                    (&left.uri, left.span.start, left.span.end).cmp(&(
                        &right.uri,
                        right.span.start,
                        right.span.end,
                    ))
                });
                edits.dedup_by(|left, right| {
                    left.uri == right.uri
                        && left.span.start == right.span.start
                        && left.span.end == right.span.end
                });
                (!edits.is_empty()).then_some(edits)
            }
            SymbolTarget::Member(target) => {
                if self.member_occurrences.iter().any(|candidate| {
                    candidate.occurrence.relationship_only
                        && self.member_occurrence_matches_target(candidate, target)
                }) {
                    // An inherited-property override links a constructor binding to a
                    // property family. Until the compiler publishes the complete
                    // editable family graph, a partial property rename would break
                    // that relation, so refuse it conservatively.
                    return None;
                }
                let declarations = self
                    .member_occurrences
                    .iter()
                    .filter(|candidate| candidate.occurrence.declaration)
                    .filter(|candidate| self.member_occurrence_matches_target(candidate, target))
                    .collect::<Vec<_>>();
                if declarations.is_empty()
                    || declarations.iter().any(|declaration| {
                        symbol_package(&declaration.occurrence.identity.owner)
                            .is_none_or(|package| self.incomplete_packages.contains(package))
                    })
                    || declarations.iter().any(|declaration| {
                        self.member_occurrences.iter().any(|candidate| {
                            candidate.occurrence.declaration
                                && candidate.occurrence.identity.owner
                                    == declaration.occurrence.identity.owner
                                && candidate.occurrence.identity.kind
                                    == declaration.occurrence.identity.kind
                                && candidate.occurrence.identity.name == new_name
                                && !self.member_occurrence_matches_target(candidate, target)
                        })
                    })
                {
                    return None;
                }
                let mut edits = self
                    .member_occurrences
                    .iter()
                    .filter(|candidate| self.member_occurrence_matches_target(candidate, target))
                    .map(|candidate| IndexedEdit {
                        uri: candidate.uri.clone(),
                        span: candidate.occurrence.span,
                        replacement: new_name.to_string(),
                    })
                    .collect::<Vec<_>>();
                edits.sort_by(|left, right| {
                    (&left.uri, left.span.start, left.span.end).cmp(&(
                        &right.uri,
                        right.span.start,
                        right.span.end,
                    ))
                });
                edits.dedup_by(|left, right| {
                    left.uri == right.uri
                        && left.span.start == right.span.start
                        && left.span.end == right.span.end
                });
                (!edits.is_empty()).then_some(edits)
            }
        }
    }

    pub(crate) fn hover(&self, uri: &str, offset: usize) -> Option<IndexedHover> {
        let target = self.target_at(uri, offset)?;
        let (symbol, alias) = match target {
            SymbolTarget::Canonical(symbol) => (symbol, None),
            SymbolTarget::Alias(alias) => (alias.target, Some(alias.alias)),
            SymbolTarget::AttributeParameter(identity) => {
                let occurrence =
                    self.attribute_parameter_occurrences
                        .iter()
                        .find(|occurrence| {
                            occurrence.uri == uri && span_contains_offset(occurrence.span, offset)
                        })?;
                let schema = self
                    .attribute_schemas
                    .get(&AttributeClassIdentity::User(identity.class.clone()))?;
                let parameter = schema.parameters.get(identity.index)?;
                return Some(IndexedHover {
                    span: occurrence.span,
                    markdown: format!(
                        "Attribute parameter `${}`: `{}`\n\nNamed attribute arguments bind to this constructor parameter by compiler identity.",
                        occurrence.name,
                        doriac::attributes::metadata_type_name(&parameter.ty)
                    ),
                });
            }
            SymbolTarget::Member(target) => {
                let occurrence = self.member_occurrence_at(uri, offset)?;
                let member = target
                    .exact_declaration
                    .and_then(|declaration| {
                        self.hierarchy_members.iter().find(|member| {
                            member.graph == target.graph && member.member.declaration == declaration
                        })
                    })
                    .or_else(|| {
                        self.hierarchy_members.iter().find(|member| {
                            member.graph == target.graph
                                && member.member.owner == target.identity.owner
                                && member.member.name == target.identity.name
                                && member.member.kind == target.identity.kind
                        })
                    })?;
                let mut markdown = format!("```doria\n{}\n```", member.member.detail);
                if let Some(documentation) = &member.member.documentation {
                    markdown.push_str("\n\n");
                    markdown.push_str(documentation);
                }
                if member.member.kind == MemberKind::Method {
                    let role = if member.member.is_override {
                        "Override"
                    } else if member.member.is_open {
                        "Open Virtual Root"
                    } else {
                        "Nonvirtual"
                    };
                    markdown.push_str(&format!(
                        "\n\n**Hierarchy Method Role:** {role}\n\n**Effective Receiver:** {}\n\n**Source Dispatch:** {}",
                        if member.member.writable_receiver {
                            "Writable"
                        } else {
                            "Readonly"
                        },
                        if occurrence.occurrence.direct_parent {
                            "Direct parent implementation (virtual dispatch bypassed)"
                        } else if member.member.virtual_root.is_some() {
                            "Virtual"
                        } else {
                            "Direct"
                        },
                    ));
                    if let Some(root) = member.member.virtual_root {
                        if let Some(label) = self.method_declaration_label(&target.graph, root) {
                            markdown
                                .push_str(&format!("\n\n**Root Virtual Declaration:** `{label}`"));
                        }
                    }
                    if let Some(parent) = member.member.overridden_declaration {
                        if let Some(label) = self.method_declaration_label(&target.graph, parent) {
                            markdown.push_str(&format!(
                                "\n\n**Nearest Overridden Declaration:** `{label}`"
                            ));
                        }
                        if let Some(parent_member) =
                            self.hierarchy_members.iter().find(|candidate| {
                                candidate.graph == target.graph
                                    && candidate.member.declaration == parent
                            })
                        {
                            if parent_member.member.detail.contains("= ...") {
                                markdown.push_str(&format!(
                                    "\n\n**Inherited Defaults:** `{}`",
                                    parent_member.member.detail
                                ));
                            }
                            if parent_member.member.detail != member.member.detail {
                                markdown.push_str(&format!(
                                    "\n\n**Override Contract:** `{}`\n\n**Effective Signature:** `{}`",
                                    parent_member.member.detail, member.member.detail
                                ));
                            }
                        }
                    }
                }
                return Some(IndexedHover {
                    span: occurrence.occurrence.span,
                    markdown,
                });
            }
        };
        let kind = self.symbol_kinds.get(&symbol)?;
        let occurrence = self.occurrences.iter().find(|occurrence| {
            occurrence.uri == uri && span_contains_offset(occurrence.span, offset)
        })?;
        let mut markdown = format!(
            "{} `{}`",
            kind_name(*kind, &symbol.qualified_name),
            symbol.qualified_name
        );
        if *kind == GlobalSymbolKind::CompilerKnownType {
            if let Some(documentation) =
                crate::compiler_known_types::documentation(&symbol.qualified_name)
            {
                markdown.push_str(&format!("\n\n{documentation}"));
            }
        }
        if let Some(declaration) = self.declaration_hovers.get(&symbol) {
            if !declaration.is_empty() && !markdown.contains(declaration) {
                markdown.push_str("\n\n");
                markdown.push_str(declaration);
            }
        }
        if let Some(alias) = alias {
            markdown.push_str(&format!("\n\nImported As `{alias}`"));
        }
        Some(IndexedHover {
            span: occurrence.span,
            markdown,
        })
    }

    fn method_declaration_label(&self, graph: &str, declaration: Span) -> Option<String> {
        self.hierarchy_members
            .iter()
            .find(|member| {
                member.graph == graph
                    && member.member.kind == MemberKind::Method
                    && member.member.declaration == declaration
            })
            .and_then(|member| {
                self.hierarchy_classes
                    .get(graph)
                    .and_then(|classes| classes.get(&member.member.owner))
                    .map(|class| format!("{}::{}", class.class.qualified_name, member.member.name))
            })
    }

    pub(crate) fn completions(&self, uri: &str) -> Vec<IndexedCompletion> {
        self.completions_matching(uri, true, PackageReach::OwnPackage, |_, _| true)
    }

    /// The next segment of every name this document can import that starts
    /// with `qualifier` (empty, or ending in `\`): a namespace, or the
    /// declaration the qualified name ends in. The names are the package's
    /// declarations and the compiler-known symbols of the document's edition.
    pub(crate) fn namespace_path_completions(
        &self,
        uri: &str,
        qualifier: &str,
        declarations_allowed: bool,
    ) -> Vec<IndexedCompletion> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let package_names = self
            .documents
            .values()
            .filter(|summary| summary.package == document.package)
            .flat_map(|summary| &summary.declarations)
            .map(|(symbol, _, kind)| (symbol, *kind));
        // The compiler's own table, which holds even while the document
        // being typed does not parse.
        let compiler_known = doriac::names::compiler_known_symbol_facts(document.edition);
        let compiler_known = compiler_known
            .iter()
            .filter(|fact| {
                fact.kind != GlobalSymbolKind::CompilerKnownAttribute
                    && !doriac::compiler_known_test::is_future_member(&fact.id.qualified_name)
            })
            .map(|fact| (&fact.id, fact.kind));
        let mut completions = HashMap::<String, IndexedCompletion>::new();
        for (symbol, kind) in package_names.chain(compiler_known) {
            let Some(rest) = symbol.qualified_name.strip_prefix(qualifier) else {
                continue;
            };
            match rest.split_once('\\') {
                Some((segment, _)) if !segment.is_empty() => {
                    let namespace = format!("{qualifier}{segment}");
                    completions
                        .entry(segment.to_string())
                        .or_insert_with(|| IndexedCompletion {
                            label: segment.to_string(),
                            kind: 9,
                            detail: format!("namespace `{namespace}`"),
                            documentation: None,
                            insert_text: None,
                            snippet: false,
                        });
                }
                Some(_) => {}
                // A name with no namespace is never written after a `\`, and
                // a namespace declaration's name holds namespace segments only.
                None if qualifier.is_empty() || !declarations_allowed => {}
                None => {
                    completions
                        .entry(rest.to_string())
                        .or_insert_with(|| self.symbol_completion(rest.to_string(), kind, symbol));
                }
            }
        }
        let mut completions = completions.into_values().collect::<Vec<_>>();
        completions.sort_by(|left, right| left.label.cmp(&right.label));
        completions
    }

    pub(crate) fn contract_completions(
        &self,
        uri: &str,
        kind: GlobalSymbolKind,
    ) -> Vec<IndexedCompletion> {
        self.completions_matching(uri, false, PackageReach::Visible, |candidate, symbol| {
            candidate == kind
                || (kind == GlobalSymbolKind::Interface
                    && candidate == GlobalSymbolKind::CompilerKnownType
                    && doriac::compiler_known_contracts::interfaces()
                        .any(|interface| interface.name == symbol.qualified_name))
        })
    }

    fn completions_matching(
        &self,
        uri: &str,
        include_unresolved: bool,
        reach: PackageReach,
        accepts: impl Fn(GlobalSymbolKind, &GlobalSymbolId) -> bool,
    ) -> Vec<IndexedCompletion> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let mut completions = HashMap::<String, IndexedCompletion>::new();
        for (symbol, source_name, kind) in &document.declarations {
            if !accepts(*kind, symbol) {
                continue;
            }
            completions.insert(
                source_name.clone(),
                self.symbol_completion(source_name.clone(), *kind, symbol),
            );
        }
        for (alias, source_target, target) in &document.imports {
            if target.is_none() && !include_unresolved {
                continue;
            }
            let kind = target
                .as_ref()
                .and_then(|target| self.symbol_kinds.get(target))
                .copied()
                .unwrap_or(GlobalSymbolKind::Class);
            if target.as_ref().is_some_and(|target| !accepts(kind, target)) {
                continue;
            }
            completions.insert(
                alias.clone(),
                self.import_completion(alias, source_target, target.as_ref(), kind),
            );
        }
        for (name, symbol, kind) in &document.compiler_known {
            if !accepts(*kind, symbol) {
                continue;
            }
            if *kind == GlobalSymbolKind::CompilerKnownAttribute
                || doriac::compiler_known_test::is_future_member(&symbol.qualified_name)
            {
                continue;
            }
            completions
                .entry(name.clone())
                .or_insert_with(|| completion(name.clone(), *kind, &symbol.qualified_name));
        }
        for summary in self.documents.values() {
            if reach == PackageReach::OwnPackage && summary.package != document.package {
                continue;
            }
            for (symbol, _, kind) in &summary.declarations {
                if !accepts(*kind, symbol)
                    || !self.reachable(
                        document.package.display_name(),
                        &document.visible_packages,
                        symbol,
                    )
                {
                    continue;
                }
                let label = if summary.namespace == document.namespace {
                    symbol
                        .qualified_name
                        .rsplit('\\')
                        .next()
                        .unwrap_or(&symbol.qualified_name)
                        .to_string()
                } else {
                    symbol.qualified_name.clone()
                };
                completions
                    .entry(label.clone())
                    .or_insert_with(|| self.symbol_completion(label, *kind, symbol));
            }
        }
        let mut completions = completions.into_values().collect::<Vec<_>>();
        completions.sort_by(|left, right| left.label.cmp(&right.label));
        completions
    }

    pub(crate) fn open_class_completions(
        &self,
        uri: &str,
        context: Option<&HierarchyContext>,
        excluded_source_name: Option<&str>,
        recovered_namespace: Option<&str>,
        recovered_imports: &[(String, String)],
    ) -> Vec<IndexedCompletion> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let current = context.and_then(|context| {
            self.hierarchy_classes
                .get(self.graph_for(uri)?)
                .and_then(|classes| classes.get(&context.class))
        });
        let mut completions = self
            .graph_for(uri)
            .and_then(|graph| self.hierarchy_classes.get(graph))
            .into_iter()
            .flat_map(|classes| classes.values())
            .filter(|candidate| candidate.class.is_open)
            .filter(|candidate| excluded_source_name != Some(candidate.class.source_name.as_str()))
            .filter(|candidate| {
                current.is_none_or(|current| {
                    candidate.class.identity != current.class.identity
                        && !candidate
                            .class
                            .ancestors
                            .contains(&current.class.qualified_name)
                })
            })
            .filter_map(|candidate| {
                let label = self.visible_class_label(
                    document,
                    candidate,
                    recovered_namespace,
                    recovered_imports,
                )?;
                let parameters = candidate.class.type_parameters.len();
                let insert_text = if candidate.class.type_parameters.is_empty() {
                    None
                } else {
                    Some(format!(
                        "{}<{}>",
                        label,
                        candidate
                            .class
                            .type_parameters
                            .iter()
                            .enumerate()
                            .map(|(index, parameter)| format!("${{{}:{parameter}}}", index + 1))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                };
                Some(IndexedCompletion {
                    label,
                    kind: 7,
                    detail: format!(
                        "Open class `{}` ({parameters} type parameter{})",
                        candidate.class.qualified_name,
                        if parameters == 1 { "" } else { "s" }
                    ),
                    documentation: Some("Compiler-validated inheritance candidate.".to_string()),
                    insert_text,
                    snippet: parameters > 0,
                })
            })
            .collect::<Vec<_>>();
        completions.sort_by(|left, right| left.label.cmp(&right.label));
        completions
    }

    pub(crate) fn override_completions(
        &self,
        graph: &str,
        context: &HierarchyContext,
    ) -> Vec<IndexedCompletion> {
        let implemented_roots = self
            .hierarchy_members
            .iter()
            .filter(|member| member.graph == graph)
            .filter(|member| member.member.owner == context.class)
            .filter_map(|member| member.member.virtual_root)
            .collect::<HashSet<_>>();
        let implemented_names = self
            .hierarchy_members
            .iter()
            .filter(|member| member.graph == graph)
            .filter(|member| member.member.owner == context.class)
            .map(|member| member.member.name.as_str())
            .collect::<HashSet<_>>();
        let parents = self.member_parents.get(graph);
        let mut owner = parents.and_then(|parents| parents.get(&context.class));
        let mut visited = HashSet::new();
        let mut completions = Vec::new();
        while let Some(parent) = owner {
            if !visited.insert(parent.clone()) {
                break;
            }
            completions.extend(
                self.hierarchy_members
                    .iter()
                    .filter(|candidate| candidate.graph == graph)
                    .filter(|candidate| candidate.member.owner == *parent)
                    .filter(|candidate| candidate.member.kind == MemberKind::Method)
                    .filter(|candidate| candidate.member.access == MemberAccess::External)
                    .filter(|candidate| candidate.member.virtual_root.is_some())
                    .filter(|candidate| {
                        candidate
                            .member
                            .virtual_root
                            .is_none_or(|root| !implemented_roots.contains(&root))
                            && !implemented_names.contains(candidate.member.name.as_str())
                    })
                    .map(|candidate| IndexedCompletion {
                        label: candidate.member.name.clone(),
                        kind: 2,
                        detail: format!("Override {}", candidate.member.detail),
                        documentation: candidate.member.documentation.clone(),
                        insert_text: candidate.member.override_stub.clone(),
                        snippet: candidate.member.override_stub.is_some(),
                    }),
            );
            owner = parents.and_then(|parents| parents.get(parent));
        }
        let mut labels = HashSet::new();
        completions.retain(|completion| labels.insert(completion.label.clone()));
        completions.sort_by(|left, right| left.label.cmp(&right.label));
        completions
    }

    pub(crate) fn parent_completions(
        &self,
        graph: &str,
        context: &HierarchyContext,
    ) -> Vec<IndexedCompletion> {
        let Some(parents) = self.member_parents.get(graph) else {
            return Vec::new();
        };
        let Some(parent) = parents.get(&context.class) else {
            return Vec::new();
        };
        let static_context = context.method.is_some_and(|method| method.is_static);
        let constructor_context = context.method.is_some_and(|method| method.constructor);
        let mut owner = Some(parent);
        let mut direct = true;
        let mut visited = HashSet::new();
        let mut names = HashSet::new();
        let mut completions = Vec::new();
        while let Some(current) = owner {
            if !visited.insert(current.clone()) {
                break;
            }
            completions.extend(
                self.hierarchy_members
                    .iter()
                    .filter(|candidate| candidate.graph == graph)
                    .filter(|candidate| candidate.member.owner == *current)
                    .filter(|candidate| candidate.member.access == MemberAccess::External)
                    .filter(|candidate| candidate.member.name != "__destruct")
                    .filter(|candidate| {
                        if candidate.member.name == "__construct" {
                            return direct && constructor_context;
                        }
                        match candidate.member.kind {
                            MemberKind::Method => !static_context || candidate.member.is_static,
                            MemberKind::Property => candidate.member.is_static,
                            MemberKind::Constant | MemberKind::EnumCase => true,
                        }
                    })
                    .filter(|candidate| names.insert(candidate.member.name.clone()))
                    .map(|candidate| IndexedCompletion {
                        label: candidate.member.name.clone(),
                        kind: match candidate.member.kind {
                            MemberKind::Method => 2,
                            MemberKind::Property => 10,
                            MemberKind::Constant | MemberKind::EnumCase => 21,
                        },
                        detail: format!("Parent member: {}", candidate.member.detail),
                        documentation: candidate.member.documentation.clone(),
                        insert_text: None,
                        snippet: false,
                    }),
            );
            owner = parents.get(current);
            direct = false;
        }
        completions.sort_by(|left, right| left.label.cmp(&right.label));
        completions
    }

    fn visible_class_label(
        &self,
        document: &DocumentSummary,
        candidate: &IndexedHierarchyClass,
        recovered_namespace: Option<&str>,
        recovered_imports: &[(String, String)],
    ) -> Option<String> {
        if !self.reachable(
            document.package.display_name(),
            &document.visible_packages,
            &candidate.class.identity,
        ) {
            return None;
        }
        if let Some((_, alias)) = recovered_imports
            .iter()
            .find(|(target, _)| target == &candidate.class.qualified_name)
        {
            return Some(alias.clone());
        }
        if let Some(alias) = document.imports.iter().find_map(|(alias, _, target)| {
            (target.as_ref() == Some(&candidate.class.identity)).then(|| alias.clone())
        }) {
            return Some(alias);
        }
        Some(self.class_label(
            candidate,
            recovered_namespace.or(document.namespace.as_deref()),
        ))
    }

    /// A class's spelling from `namespace`: its short name in its own
    /// namespace, otherwise its qualified name, which is absolute.
    fn class_label(&self, candidate: &IndexedHierarchyClass, namespace: Option<&str>) -> String {
        let candidate_namespace = self
            .documents
            .get(&candidate.uri)
            .and_then(|document| document.namespace.as_deref());
        if candidate_namespace == namespace {
            candidate.class.source_name.clone()
        } else {
            candidate.class.qualified_name.clone()
        }
    }

    /// Whether a source of `package` that may name `visible_packages` can
    /// name `symbol`: the compiler's package visibility plus `internal`.
    fn reachable(
        &self,
        package: &str,
        visible_packages: &BTreeSet<String>,
        symbol: &GlobalSymbolId,
    ) -> bool {
        let Some(owner) = symbol_package(symbol) else {
            return true;
        };
        let owner = owner.display_name();
        owner == package
            || (visible_packages.contains(owner)
                && self.symbol_access.get(symbol) != Some(&MemberAccess::Internal))
    }

    pub(crate) fn add_package_placements(
        &mut self,
        graph: &str,
        placements: Vec<PackagePlacement>,
    ) {
        self.package_placements
            .entry(graph.to_string())
            .or_default()
            .extend(placements);
    }

    /// The graph and package that own a source at `path`, which need not
    /// exist yet: the package whose root holds it most closely.
    pub(crate) fn placement_for(&self, path: &Path) -> Option<(&str, &PackagePlacement)> {
        self.package_placements
            .iter()
            .flat_map(|(graph, placements)| {
                placements
                    .iter()
                    .map(move |placement| (graph.as_str(), placement))
            })
            .filter(|(_, placement)| path.starts_with(&placement.root))
            .max_by_key(|(_, placement)| placement.root.components().count())
    }

    /// The open classes a new class may extend and the interfaces it may
    /// implement, spelled from the viewpoint's namespace. Editor completion
    /// after `extends` and `implements` applies the same visibility.
    pub(crate) fn supertype_candidates(
        &self,
        viewpoint: &TypeViewpoint<'_>,
    ) -> SupertypeCandidates {
        let mut classes = self
            .hierarchy_classes
            .get(viewpoint.graph)
            .into_iter()
            .flat_map(HashMap::values)
            .filter(|candidate| candidate.class.is_open)
            .filter(|candidate| {
                self.reachable(
                    viewpoint.package,
                    viewpoint.visible_packages,
                    &candidate.class.identity,
                )
            })
            .map(|candidate| SupertypeCandidate {
                label: self.class_label(candidate, viewpoint.namespace),
                qualified_name: candidate.class.qualified_name.clone(),
                type_parameters: candidate.class.type_parameters.clone(),
            })
            .collect::<Vec<_>>();

        let mut interfaces = HashMap::<String, SupertypeCandidate>::new();
        let graph_documents = self
            .documents
            .values()
            .filter(|summary| summary.graphs.iter().any(|graph| graph == viewpoint.graph));
        for summary in graph_documents.clone() {
            for (symbol, source_name, kind) in &summary.declarations {
                if *kind != GlobalSymbolKind::Interface
                    || !self.reachable(viewpoint.package, viewpoint.visible_packages, symbol)
                {
                    continue;
                }
                let label = if summary.namespace.as_deref() == viewpoint.namespace {
                    source_name.clone()
                } else {
                    symbol.qualified_name.clone()
                };
                interfaces
                    .entry(symbol.qualified_name.clone())
                    .or_insert(SupertypeCandidate {
                        label,
                        qualified_name: symbol.qualified_name.clone(),
                        type_parameters: Vec::new(),
                    });
            }
        }
        if let Some(edition) = graph_documents.map(|summary| summary.edition).next() {
            for known in doriac::names::compiler_known_symbol_facts(edition) {
                if known.kind == GlobalSymbolKind::CompilerKnownType
                    && doriac::compiler_known_contracts::interfaces()
                        .any(|interface| interface.name == known.id.qualified_name)
                {
                    interfaces.entry(known.id.qualified_name.clone()).or_insert(
                        SupertypeCandidate {
                            label: known.source_name.clone(),
                            qualified_name: known.id.qualified_name.clone(),
                            type_parameters: Vec::new(),
                        },
                    );
                }
            }
        }

        classes.sort_by(|left, right| left.label.cmp(&right.label));
        let mut interfaces = interfaces.into_values().collect::<Vec<_>>();
        interfaces.sort_by(|left, right| left.label.cmp(&right.label));
        SupertypeCandidates {
            classes,
            interfaces,
        }
    }

    pub(crate) fn test_symbols(&self, query: &str) -> Vec<IndexedTestSymbol> {
        let query = query.to_ascii_lowercase();
        self.test_symbols
            .iter()
            .filter(|symbol| query.is_empty() || symbol.name.to_ascii_lowercase().contains(&query))
            .cloned()
            .collect()
    }

    pub(crate) fn import_candidates(
        &self,
        uri: &str,
        name: &str,
        role: GlobalReferenceRole,
    ) -> Vec<IndexedImportCandidate> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let mut candidates = HashMap::<String, IndexedImportCandidate>::new();
        for summary in self.documents.values() {
            if summary.package != document.package || summary.namespace == document.namespace {
                continue;
            }
            for (symbol, source_name, kind) in &summary.declarations {
                if source_name != name
                    || !import_kind_matches_reference_role(*kind, role)
                    || self.declaration_counts.get(symbol) != Some(&1)
                {
                    continue;
                }
                candidates.insert(
                    symbol.qualified_name.clone(),
                    IndexedImportCandidate {
                        target: symbol.qualified_name.clone(),
                        class_like: is_class_like_import_kind(*kind),
                    },
                );
            }
        }
        let mut candidates = candidates.into_values().collect::<Vec<_>>();
        candidates.sort_by(|left, right| left.target.cmp(&right.target));
        candidates
    }

    pub(crate) fn attribute_completions(&self, uri: &str) -> Vec<IndexedCompletion> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let mut completions = HashMap::<String, IndexedCompletion>::new();
        for name in doriac::names::COMPILER_KNOWN_ATTRIBUTES {
            completions.insert(
                name.to_string(),
                IndexedCompletion {
                    label: name.to_string(),
                    kind: 7,
                    detail: format!("Compiler-known attribute `{name}`"),
                    documentation: Some(compiler_known_attribute_documentation(name)),
                    insert_text: None,
                    snippet: false,
                },
            );
        }
        for schema in self.attribute_schemas.values() {
            let Some(label) = self.attribute_source_name(document, schema) else {
                continue;
            };
            completions
                .entry(label.clone())
                .or_insert_with(|| IndexedCompletion {
                    label,
                    kind: 7,
                    detail: format!("Typed attribute `{}`", schema.canonical_name),
                    documentation: Some(attribute_schema_completion_documentation(schema)),
                    insert_text: None,
                    snippet: false,
                });
        }
        let mut completions = completions.into_values().collect::<Vec<_>>();
        completions.sort_by(|left, right| left.label.cmp(&right.label));
        completions
    }

    pub(crate) fn attribute_argument_completions(
        &self,
        uri: &str,
        source_name: &str,
        positional_count: usize,
        supplied_names: &HashSet<String>,
        _named_started: bool,
    ) -> Vec<IndexedCompletion> {
        let Some(document) = self.documents.get(uri) else {
            return Vec::new();
        };
        let Some(schema) = self.attribute_schema_for_source_name(document, source_name) else {
            return Vec::new();
        };
        schema
            .parameters
            .iter()
            .filter(|parameter| parameter.index >= positional_count)
            .filter(|parameter| !supplied_names.contains(&parameter.name))
            .map(attribute_parameter_completion)
            .collect()
    }

    fn attribute_source_name(
        &self,
        document: &DocumentSummary,
        schema: &AttributeClassSchema,
    ) -> Option<String> {
        match &schema.identity {
            AttributeClassIdentity::CompilerKnown(_) => Some(schema.canonical_name.clone()),
            AttributeClassIdentity::User(symbol) => {
                if self.symbol_access.get(symbol) == Some(&MemberAccess::Internal)
                    && symbol_package(symbol) != Some(&document.package)
                {
                    return None;
                }
                if let Some((alias, _, _)) = document
                    .imports
                    .iter()
                    .find(|(_, _, target)| target.as_ref() == Some(symbol))
                {
                    return Some(alias.clone());
                }
                if schema.package != document.package {
                    return None;
                }
                let (namespace, short) = schema.canonical_name.rsplit_once('\\').map_or(
                    (None, schema.canonical_name.as_str()),
                    |(namespace, short)| (Some(namespace), short),
                );
                if namespace == document.namespace.as_deref() {
                    Some(short.to_string())
                } else {
                    Some(schema.canonical_name.clone())
                }
            }
        }
    }

    fn attribute_schema_for_source_name(
        &self,
        document: &DocumentSummary,
        source_name: &str,
    ) -> Option<&AttributeClassSchema> {
        self.attribute_schemas.values().find(|schema| {
            self.attribute_source_name(document, schema).as_deref() == Some(source_name)
                || schema.canonical_name == source_name
        })
    }
}

pub(crate) fn unique_locations(mut locations: Vec<IndexedLocation>) -> Vec<IndexedLocation> {
    locations.sort_by(|left, right| {
        (&left.uri, left.span.start, left.span.end).cmp(&(
            &right.uri,
            right.span.start,
            right.span.end,
        ))
    });
    locations.dedup_by(|left, right| {
        left.uri == right.uri
            && left.span.start == right.span.start
            && left.span.end == right.span.end
    });
    locations
}

fn indexed_location(occurrence: &IndexedOccurrence) -> IndexedLocation {
    IndexedLocation {
        uri: occurrence.uri.clone(),
        span: occurrence.span,
    }
}

fn symbol_package(symbol: &GlobalSymbolId) -> Option<&PackageIdentity> {
    match &symbol.owner {
        doriac::names::GlobalSymbolOwner::Package(package) => Some(package),
        doriac::names::GlobalSymbolOwner::CompilerKnown(_) => None,
    }
}

fn import_kind_matches_reference_role(kind: GlobalSymbolKind, role: GlobalReferenceRole) -> bool {
    match role {
        GlobalReferenceRole::Type
        | GlobalReferenceRole::Extends
        | GlobalReferenceRole::Implements
        | GlobalReferenceRole::Uses
        | GlobalReferenceRole::TraitAdaptation
        | GlobalReferenceRole::Throws
        | GlobalReferenceRole::Catch
        | GlobalReferenceRole::TypeTest
        | GlobalReferenceRole::MatchPattern => matches!(
            kind,
            GlobalSymbolKind::Class
                | GlobalSymbolKind::Enum
                | GlobalSymbolKind::Interface
                | GlobalSymbolKind::Trait
                | GlobalSymbolKind::CompilerKnownType
        ),
        GlobalReferenceRole::Constructor => kind == GlobalSymbolKind::Class,
        GlobalReferenceRole::StaticQualifier => matches!(
            kind,
            GlobalSymbolKind::Class
                | GlobalSymbolKind::Enum
                | GlobalSymbolKind::Interface
                | GlobalSymbolKind::Trait
                | GlobalSymbolKind::CompilerKnownType
        ),
        GlobalReferenceRole::FunctionCall => matches!(
            kind,
            GlobalSymbolKind::Function | GlobalSymbolKind::CompilerKnownIntrinsic
        ),
        GlobalReferenceRole::TestDeclaration => {
            kind == GlobalSymbolKind::CompilerKnownTestDeclaration
        }
        GlobalReferenceRole::Value => kind == GlobalSymbolKind::Constant,
        GlobalReferenceRole::AttributeClass => matches!(
            kind,
            GlobalSymbolKind::Class | GlobalSymbolKind::CompilerKnownAttribute
        ),
        GlobalReferenceRole::ImportTarget
        | GlobalReferenceRole::ImportAliasUse
        | GlobalReferenceRole::Include => false,
    }
}

fn is_class_like_import_kind(kind: GlobalSymbolKind) -> bool {
    matches!(
        kind,
        GlobalSymbolKind::Class
            | GlobalSymbolKind::Enum
            | GlobalSymbolKind::Interface
            | GlobalSymbolKind::Trait
            | GlobalSymbolKind::CompilerKnownType
            | GlobalSymbolKind::CompilerKnownAttribute
    )
}

fn span_contains(outer: Span, inner: Span) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn span_contains_offset(span: Span, offset: usize) -> bool {
    span.start <= offset && offset < span.end
}

fn replace_final_segment(source: &str, new_name: &str) -> String {
    source.rsplit_once('\\').map_or_else(
        || new_name.to_string(),
        |(prefix, _)| format!("{prefix}\\{new_name}"),
    )
}

pub(crate) fn is_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    matches!(characters.next(), Some(first) if first == '_' || first.is_ascii_alphabetic())
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

fn kind_name(kind: GlobalSymbolKind, qualified_name: &str) -> &'static str {
    if doriac::inline_value::InlineValueKind::for_name(qualified_name).is_some() {
        return "Inline Copy Value";
    }
    match kind {
        GlobalSymbolKind::Class => "Class",
        GlobalSymbolKind::Enum => "Enum",
        GlobalSymbolKind::Interface => "Interface",
        GlobalSymbolKind::Trait => "Trait",
        GlobalSymbolKind::Function => "Function",
        GlobalSymbolKind::Constant => "Constant",
        GlobalSymbolKind::ForeignAggregate => "Foreign Struct Or Union",
        GlobalSymbolKind::CompilerKnownType => "Compiler-Known Type",
        GlobalSymbolKind::CompilerKnownIntrinsic => "Language Intrinsic",
        GlobalSymbolKind::CompilerKnownAttribute => "Compiler-Known Attribute",
        GlobalSymbolKind::CompilerKnownTestDeclaration => "Compiler-Known Test Declaration",
    }
}

fn completion_kind(kind: GlobalSymbolKind, qualified_name: &str) -> u32 {
    match kind {
        GlobalSymbolKind::Class => 7,
        GlobalSymbolKind::Enum => 13,
        GlobalSymbolKind::Interface | GlobalSymbolKind::Trait => 8,
        GlobalSymbolKind::Function
        | GlobalSymbolKind::CompilerKnownIntrinsic
        | GlobalSymbolKind::CompilerKnownTestDeclaration => 3,
        GlobalSymbolKind::Constant => 21,
        GlobalSymbolKind::ForeignAggregate => 22,
        GlobalSymbolKind::CompilerKnownType => {
            crate::compiler_known_types::completion_kind(qualified_name)
        }
        GlobalSymbolKind::CompilerKnownAttribute => 7,
    }
}

/// Each import of `facts` with the symbol the compiler resolved its target to.
fn import_targets(
    facts: &doriac::names::GlobalSymbolFacts,
) -> Vec<(&doriac::names::ImportFact, Option<GlobalSymbolId>)> {
    facts
        .imports
        .iter()
        .map(|import| {
            let target = facts
                .references
                .iter()
                .find(|reference| {
                    reference.role == GlobalReferenceRole::ImportTarget
                        && reference.source_span == import.target_span
                })
                .map(|reference| reference.symbol_id.clone());
            (import, target)
        })
        .collect()
}

impl OpenDocumentIndex {
    /// A completion shows a function with its documentation, Safety section
    /// included, and a compiler-known type with what it is.
    fn symbol_documentation(
        &self,
        kind: GlobalSymbolKind,
        symbol: &GlobalSymbolId,
    ) -> Option<String> {
        if kind == GlobalSymbolKind::Function {
            return self.declaration_hovers.get(symbol).cloned();
        }
        known_type_documentation(kind, &symbol.qualified_name)
    }

    fn symbol_completion(
        &self,
        label: String,
        kind: GlobalSymbolKind,
        symbol: &GlobalSymbolId,
    ) -> IndexedCompletion {
        IndexedCompletion {
            documentation: self.symbol_documentation(kind, symbol),
            ..completion(label, kind, &symbol.qualified_name)
        }
    }

    fn import_completion(
        &self,
        alias: &str,
        source_target: &str,
        target: Option<&GlobalSymbolId>,
        kind: GlobalSymbolKind,
    ) -> IndexedCompletion {
        let detail = target.map_or_else(
            || format!("Unresolved import `{source_target}`"),
            |target| {
                format!(
                    "Imported {} `{}`",
                    kind_name(kind, &target.qualified_name),
                    target.qualified_name
                )
            },
        );
        IndexedCompletion {
            label: alias.to_string(),
            kind: completion_kind(
                kind,
                target.map_or(source_target, |target| target.qualified_name.as_str()),
            ),
            detail,
            documentation: target.and_then(|target| self.symbol_documentation(kind, target)),
            insert_text: None,
            snippet: false,
        }
    }

    /// The imports of one source in `facts`, offered the way an indexed
    /// document's imports are. Used for a source that does not parse as
    /// written, whose facts come from a repaired copy.
    pub(crate) fn import_completions(
        &self,
        facts: &doriac::names::GlobalSymbolFacts,
        source: doriac::source::SourceId,
    ) -> Vec<IndexedCompletion> {
        import_targets(facts)
            .into_iter()
            .filter(|(import, _)| import.alias_span.source == source)
            .map(|(import, target)| {
                let kind = target
                    .as_ref()
                    .and_then(|target| {
                        facts
                            .declarations
                            .iter()
                            .map(|declaration| (&declaration.id, declaration.kind))
                            .chain(
                                facts
                                    .compiler_known
                                    .iter()
                                    .map(|known| (&known.id, known.kind)),
                            )
                            .find(|(id, _)| *id == target)
                            .map(|(_, kind)| kind)
                            .or_else(|| self.symbol_kinds.get(target).copied())
                    })
                    .unwrap_or(GlobalSymbolKind::Class);
                self.import_completion(&import.alias, &import.target, target.as_ref(), kind)
            })
            .collect()
    }
}

/// The completion item the index offers for a declaration whose own hover is
/// `hover`.
pub(crate) fn declaration_completion(
    declaration: &doriac::names::GlobalSymbolDeclaration,
    hover: Option<String>,
) -> IndexedCompletion {
    IndexedCompletion {
        documentation: hover.filter(|_| declaration.kind == GlobalSymbolKind::Function),
        ..completion(
            declaration.source_name.clone(),
            declaration.kind,
            &declaration.qualified_name,
        )
    }
}

/// What the compiler's own type `qualified_name` is.
fn known_type_documentation(kind: GlobalSymbolKind, qualified_name: &str) -> Option<String> {
    (kind == GlobalSymbolKind::CompilerKnownType)
        .then(|| crate::compiler_known_types::documentation(qualified_name))
        .flatten()
}

fn completion(label: String, kind: GlobalSymbolKind, qualified_name: &str) -> IndexedCompletion {
    IndexedCompletion {
        label,
        kind: completion_kind(kind, qualified_name),
        detail: format!("{} `{qualified_name}`", kind_name(kind, qualified_name)),
        documentation: known_type_documentation(kind, qualified_name),
        insert_text: None,
        snippet: false,
    }
}

fn attribute_parameter_completion(parameter: &AttributeSchemaParameter) -> IndexedCompletion {
    let default = if parameter.has_default {
        " (default available)"
    } else {
        ""
    };
    IndexedCompletion {
        label: parameter.name.clone(),
        kind: 5,
        detail: format!(
            "Attribute argument `{}`: `{}`{default}",
            parameter.name,
            doriac::attributes::metadata_type_name(&parameter.ty)
        ),
        documentation: None,
        insert_text: None,
        snippet: false,
    }
}

fn attribute_schema_completion_documentation(schema: &AttributeClassSchema) -> String {
    let signature = schema
        .parameters
        .iter()
        .map(|parameter| {
            format!(
                "{} ${}{}",
                doriac::attributes::metadata_type_name(&parameter.ty),
                parameter.name,
                if parameter.has_default {
                    " = default"
                } else {
                    ""
                }
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let effect = crate::compiler_known_types::attribute_effect(&schema.canonical_name)
        .unwrap_or("Metadata only. Attribute constructors are not executed.");
    format!(
        "```doria\n#[{}({signature})]\n```\n\n{effect}",
        schema.canonical_name
    )
}

fn compiler_known_attribute_documentation(name: &str) -> String {
    if let Some(effect) = crate::compiler_known_types::attribute_effect(name) {
        return effect.to_string();
    }
    match name {
        "Attribute" => "Marks a readonly, non-generic class as a typed attribute schema. Metadata only; constructors are not executed and no runtime reflection is provided.",
        "PHPExport" => "Marks a declaration for export to PHP. Metadata only: the bridge that exports it is not available yet.",
        _ => "Compiler-known attribute metadata.",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_graph::{analyze_open_graph, OpenSource};
    use doriac::incremental::CompilationSession;
    use doriac::source::{ExpansionId, SourceId};

    #[test]
    fn inline_copy_presentations_preserve_imports_and_user_classes() {
        for (name, arguments) in [
            (doriac::compiler_known_time::DURATION, ""),
            (doriac::compiler_known_time::DEADLINE, ""),
            (
                doriac::compiler_known_stream::REGISTRATION_KEY,
                "<Doria\\Std\\Io\\ReadableFile>",
            ),
        ] {
            let short = name.rsplit('\\').next().unwrap();
            let source = format!(
                "namespace App; use {name} as TimeValue; class {short} {{}} \
                function inspect(TimeValue{arguments} $value): void {{}}"
            );
            let uri = "file:///workspace/time-values.doria";
            let snapshot = AnalysisSnapshot::analyze(uri, &source);
            assert!(
                snapshot.diagnostics().is_empty(),
                "{:?}",
                snapshot.diagnostics()
            );
            let index =
                OpenDocumentIndex::rebuild(std::iter::once(("graph".to_string(), uri, &snapshot)));
            let completions = index.completions(uri);
            let alias = completions
                .iter()
                .find(|item| item.label == "TimeValue")
                .unwrap();
            assert_eq!(alias.kind, 22);
            assert!(alias.detail.contains("Inline Copy Value"));
            let user_class = completions.iter().find(|item| item.label == short).unwrap();
            assert_eq!(user_class.kind, 7);
            assert!(user_class.detail.contains("Class"));
        }
    }

    #[test]
    fn composition_references_do_not_require_a_rename_proof() {
        let uri = "file:///workspace/traits.doria";
        for (adaptation, refused) in [
            ("uses Selected;", false),
            (
                "uses Selected, Other { Selected::value insteadof Other; }",
                true,
            ),
        ] {
            let source = format!("trait Selected {{ function value(): int {{ return 1; }} }} trait Other {{ function value(): int {{ return 2; }} }} class Owner {{ {adaptation} }} function read(Owner $owner): int {{ return $owner->value(); }}");
            let snapshot = AnalysisSnapshot::analyze(uri, &source);
            assert!(
                snapshot.diagnostics().is_empty(),
                "{:?}",
                snapshot.diagnostics()
            );
            let declaration = source.find("value").unwrap();
            let call = source.rfind("value").unwrap();
            for incomplete in [false, true] {
                let mut index = OpenDocumentIndex::rebuild(std::iter::once((
                    "graph".to_string(),
                    uri,
                    &snapshot,
                )));
                let targets = index.composition_targets_at(uri, declaration);
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].1.refusal.is_some(), refused);
                if incomplete {
                    index
                        .incomplete_packages
                        .insert(snapshot.compilation_context().package.clone());
                }
                for include_declaration in [false, true] {
                    let references = index
                        .composition_references(uri, declaration, include_declaration)
                        .expect("known references remain available");
                    assert!(references
                        .iter()
                        .any(|location| location.uri == uri && location.span.start == call));
                    assert_eq!(
                        references
                            .iter()
                            .any(|location| location.span.start == declaration),
                        include_declaration
                    );
                }
                assert_eq!(
                    index
                        .composition_rename_edits(uri, declaration, "renamed")
                        .is_err(),
                    refused || incomplete
                );
            }
        }
    }

    #[test]
    fn ambiguous_composed_source_references_keep_each_known_target() {
        let uri = "file:///workspace/contexts.doria";
        let source = "trait Read { function read(): int { return $this->value(); } } class First { uses Read; function value(): int { return 1; } } class Second { uses Read; function value(): int { return 2; } }";
        let snapshot = AnalysisSnapshot::analyze(uri, source);
        assert!(
            snapshot.diagnostics().is_empty(),
            "{:?}",
            snapshot.diagnostics()
        );
        let index =
            OpenDocumentIndex::rebuild(std::iter::once(("graph".to_string(), uri, &snapshot)));
        let call = source.find("value").unwrap();
        let references = index
            .composition_references(uri, call, true)
            .expect("both compiler-known contexts");
        for (offset, _) in source.match_indices("value") {
            assert!(
                references
                    .iter()
                    .any(|location| location.uri == uri && location.span.start == offset),
                "{references:?}"
            );
        }
        assert_eq!(references.len(), 3);
        assert!(index
            .composition_rename_edits(uri, call, "renamed")
            .is_err());
    }

    #[test]
    fn composed_source_presentations_keep_every_package_graph() {
        let uri = "file:///shared/values.doria";
        let source = "namespace Api; trait Values<T> { function value(T $value): T { return $value; } function again(T $value): T { return $this->value($value); } }";
        let mut graphs = Vec::new();
        for (package, class, ty) in [
            ("app/first", "First", "int"),
            ("app/second", "Second", "string"),
        ] {
            let composer =
                format!("namespace App; use Api\\Values; class {class} {{ uses Values<{ty}>; }}");
            let class_uri = format!("file:///{package}/class.doria");
            let graph = analyze_open_graph(
                package,
                &[
                    OpenSource {
                        uri,
                        relative_path: "values.doria".into(),
                        text: source,
                    },
                    OpenSource {
                        uri: &class_uri,
                        relative_path: "class.doria".into(),
                        text: &composer,
                    },
                ],
                &mut CompilationSession::default(),
            )
            .unwrap();
            assert!(graph.documents[uri].analysis.diagnostics().is_empty());
            graphs.push((package, graph));
        }
        let offset = source.find("->value").unwrap() + 2;
        let recovered = AnalysisSnapshot::merge_recovered_compositions(
            graphs
                .iter()
                .map(|(_, graph)| graph.documents[uri].analysis.clone())
                .collect(),
        )
        .unwrap();
        assert_eq!(
            recovered
                .signature_help_at_offset(offset + "value(".len())
                .unwrap()
                .len(),
            2
        );
        let recovered_members = recovered.member_completions_at_offset(offset).unwrap();
        assert_eq!(
            recovered_members
                .iter()
                .filter(|item| item.label == "value")
                .count(),
            2
        );
        let mut expected = None;
        for reverse in [false, true] {
            if reverse {
                graphs.reverse();
            }
            let mut index = OpenDocumentIndex::default();
            for (id, graph) in &graphs {
                for (source_uri, document) in &graph.documents {
                    index.add_document(id, source_uri, &document.analysis);
                }
            }
            let view = index.composed_presentation(uri).unwrap();
            let hover = view.hover(offset).unwrap();
            let signatures = view.signatures(offset + "value(".len()).unwrap();
            let completions = view.completions(offset).unwrap();
            assert_eq!(signatures.len(), 2, "{signatures:?}");
            for (class, ty) in [("First", "int"), ("Second", "string")] {
                assert!(
                    hover.markdown.contains(&format!("App\\{class}::again")),
                    "{hover:?}"
                );
                let signature = format!("{ty} $value): {ty}");
                assert!(
                    signatures
                        .iter()
                        .any(|item| item.label.contains(&signature)),
                    "{signatures:?}"
                );
                assert!(
                    completions
                        .iter()
                        .any(|item| item.label == "value" && item.detail.contains(&signature)),
                    "{completions:?}"
                );
            }
            let result = (hover.markdown, signatures, completions);
            if let Some(expected) = &expected {
                assert_eq!(expected, &result);
            }
            expected = Some(result);
            assert_eq!(index.diagnostic_groups(uri).unwrap().len(), 2);
        }
    }

    #[test]
    fn shared_trait_diagnostics_remain_grouped_by_compiler_graph() {
        let uri = "file:///shared/read.doria";
        let source = "trait ReadLimit { function read(): int { return self::LIMIT; } }";
        let mut index = OpenDocumentIndex::default();
        for (package, value) in [("app/first", "1"), ("app/second", "\"invalid\"")] {
            let composer = format!("class Owner {{ const LIMIT = {value}; uses ReadLimit; }}");
            let graph = analyze_open_graph(
                package,
                &[
                    OpenSource {
                        uri,
                        relative_path: "read.doria".into(),
                        text: source,
                    },
                    OpenSource {
                        uri: "file:///composer.doria",
                        relative_path: "composer.doria".into(),
                        text: &composer,
                    },
                ],
                &mut CompilationSession::default(),
            )
            .unwrap();
            index.add_document(package, uri, &graph.documents[uri].analysis);
        }
        let groups = index.diagnostic_groups(uri).unwrap();
        assert_eq!(groups.len(), 2);
        assert!(groups[0].is_empty(), "{:?}", groups[0]);
        assert!(
            !groups[1].is_empty(),
            "the second composer must not disappear behind the first source snapshot"
        );
    }

    #[test]
    fn composed_declarations_do_not_collapse_to_authored_locations() {
        let mut index = OpenDocumentIndex::default();
        index
            .source_uris
            .insert(("first".into(), SourceId(1)), "file:///trait.doria".into());
        index
            .source_uris
            .insert(("second".into(), SourceId(2)), "file:///trait.doria".into());
        let authored = Span::in_source(SourceId(1), 10, 20);
        let first = authored.in_expansion(ExpansionId(1));
        let second = authored.in_expansion(ExpansionId(2));

        assert!(index.same_declaration("first", first, "first", first));
        assert!(!index.same_declaration("first", first, "first", second));
        assert!(!index.same_declaration("first", first, "first", authored));
        let other_graph = Span::in_source(SourceId(2), 10, 20);
        assert!(!index.same_declaration(
            "first",
            first,
            "second",
            other_graph.in_expansion(ExpansionId(1))
        ));
        assert!(index.same_declaration("first", authored, "second", other_graph));
    }
}
