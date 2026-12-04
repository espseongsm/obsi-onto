//! The checks of `ontology/shapes.ttl`, written directly in Rust without a SHACL engine.
//! Keep this table and that file the same; a test compares their paths.

use std::collections::BTreeSet;

use super::ONTO;
use super::graph::{Graph, RDF_TYPE, Term};

/// The value rule of one property. A property in `shapes.ttl` has at most one.
#[derive(Clone, Copy)]
enum Rule {
    Any,
    /// `sh:class`: an IRI with this `rdf:type`. The schema has no subclasses.
    Class(&'static str),
    /// `sh:datatype xsd:string`: a literal without a datatype is a string.
    Text,
    /// `sh:datatype xsd:boolean`
    Boolean,
    /// `sh:minInclusive`: an integer at or above this value.
    AtLeast(i64),
}

struct Property {
    path: &'static str,
    rule: Rule,
    min: usize,
    max: Option<usize>,
}

struct Shape {
    name: &'static str,
    targets: &'static [&'static str],
    properties: &'static [Property],
}

const fn property(path: &'static str, rule: Rule) -> Property {
    Property {
        path,
        rule,
        min: 1,
        max: None,
    }
}

const SHAPES: &[Shape] = &[
    Shape {
        name: "SectionShape",
        targets: &["Section"],
        properties: &[
            Property {
                max: Some(1),
                ..property("note", Rule::Class("Note"))
            },
            property("sourceHash", Rule::Text),
            property("startLine", Rule::AtLeast(1)),
            property("endLine", Rule::AtLeast(1)),
            property("revision", Rule::AtLeast(1)),
        ],
    },
    Shape {
        name: "RelationShape",
        targets: &["Relation"],
        properties: &[
            property("source", Rule::Class("Section")),
            property("target", Rule::Class("Note")),
            property("origin", Rule::Any),
        ],
    },
    Shape {
        name: "ClaimShape",
        targets: &["Claim", "Activity"],
        properties: &[
            property("source", Rule::Class("Section")),
            property("about", Rule::Class("Topic")),
        ],
    },
    Shape {
        name: "SourceShape",
        targets: &["Source"],
        properties: &[
            property("source", Rule::Class("Section")),
            property("url", Rule::Text),
            property("verified", Rule::Boolean),
        ],
    },
];

fn conforms(graph: &Graph, rule: Rule, value: &Term) -> bool {
    match (rule, value) {
        (Rule::Any, _) | (Rule::Text, Term::Text(_)) | (Rule::Boolean, Term::Boolean(_)) => true,
        (Rule::Class(class), Term::Iri(_)) => {
            graph.has(value, RDF_TYPE, &Term::Iri(format!("{ONTO}{class}")))
        }
        (Rule::AtLeast(minimum), Term::Integer(number)) => *number >= minimum,
        _ => false,
    }
}

fn describe(term: &Term) -> String {
    match term {
        Term::Iri(iri) => format!("<{iri}>"),
        Term::Text(text) => format!("{text:?}"),
        Term::Integer(number) => number.to_string(),
        Term::Boolean(flag) => flag.to_string(),
    }
}

/// One line for each failed check; an empty list means that the graph conforms.
pub fn violations(graph: &Graph) -> Vec<String> {
    let mut found = Vec::new();
    for shape in SHAPES {
        let focus: BTreeSet<&Term> = shape
            .targets
            .iter()
            .flat_map(|class| graph.subjects(RDF_TYPE, &Term::Iri(format!("{ONTO}{class}"))))
            .collect();
        for node in focus {
            for property in shape.properties {
                let values: Vec<&Term> = graph
                    .objects(node, &format!("{ONTO}{}", property.path))
                    .collect();
                if values.len() < property.min || property.max.is_some_and(|max| values.len() > max)
                {
                    found.push(format!(
                        "{} {} o:{}: {} values",
                        shape.name,
                        describe(node),
                        property.path,
                        values.len()
                    ));
                }
                for value in values {
                    if !conforms(graph, property.rule, value) {
                        found.push(format!(
                            "{} {} o:{}: wrong value {}",
                            shape.name,
                            describe(node),
                            property.path,
                            describe(value)
                        ));
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    #[test]
    fn table_has_the_targets_and_paths_of_shapes_ttl() {
        let file = include_str!("../../ontology/shapes.ttl");
        let names = |pattern: &str| -> Vec<String> {
            Regex::new(pattern)
                .unwrap()
                .captures_iter(file)
                .map(|found| found[1].to_string())
                .collect()
        };
        let targets: Vec<&str> = SHAPES
            .iter()
            .flat_map(|shape| shape.targets)
            .copied()
            .collect();
        let paths: Vec<&str> = SHAPES
            .iter()
            .flat_map(|shape| shape.properties)
            .map(|property| property.path)
            .collect();
        assert_eq!(names(r"sh:targetClass o:(\w+)"), targets);
        assert_eq!(names(r"sh:path o:(\w+)"), paths);
        assert_eq!(
            names(r"o:(\w+) a sh:NodeShape"),
            SHAPES.iter().map(|s| s.name).collect::<Vec<_>>()
        );
    }

    fn section_graph(hash: Term, start: Term) -> Graph {
        let mut graph = Graph::default();
        let (section, note) = ("urn:section", "urn:note");
        graph.add(section, RDF_TYPE, Term::Iri(format!("{ONTO}Section")));
        graph.add(note, RDF_TYPE, Term::Iri(format!("{ONTO}Note")));
        graph.add(section, &format!("{ONTO}note"), Term::Iri(note.into()));
        graph.add(section, &format!("{ONTO}sourceHash"), hash);
        graph.add(section, &format!("{ONTO}startLine"), start);
        graph.add(section, &format!("{ONTO}endLine"), Term::Integer(2));
        graph.add(section, &format!("{ONTO}revision"), Term::Integer(1));
        graph
    }

    #[test]
    fn finds_counts_classes_datatypes_and_minimums() {
        assert!(violations(&section_graph(Term::Text("h".into()), Term::Integer(1))).is_empty());
        let wrong = violations(&section_graph(Term::Integer(7), Term::Integer(0)));
        assert_eq!(
            wrong,
            [
                "SectionShape <urn:section> o:sourceHash: wrong value 7",
                "SectionShape <urn:section> o:startLine: wrong value 0",
            ]
        );

        let mut graph = section_graph(Term::Text("h".into()), Term::Text("1".into()));
        graph.add(
            "urn:section",
            &format!("{ONTO}note"),
            Term::Iri("urn:other".into()),
        );
        let relation = "urn:relation";
        graph.add(relation, RDF_TYPE, Term::Iri(format!("{ONTO}Relation")));
        graph.add(
            relation,
            &format!("{ONTO}target"),
            Term::Iri("urn:section".into()),
        );
        let found = violations(&graph);
        assert!(found.contains(&"SectionShape <urn:section> o:note: 2 values".to_string()));
        assert!(
            found.contains(
                &"SectionShape <urn:section> o:note: wrong value <urn:other>".to_string()
            )
        );
        assert!(
            found
                .contains(&"SectionShape <urn:section> o:startLine: wrong value \"1\"".to_string())
        );
        assert!(found.contains(&"RelationShape <urn:relation> o:source: 0 values".to_string()));
        assert!(found.contains(
            &"RelationShape <urn:relation> o:target: wrong value <urn:section>".to_string()
        ));
        assert!(found.contains(&"RelationShape <urn:relation> o:origin: 0 values".to_string()));
        assert_eq!(found.len(), 6);
    }
}
