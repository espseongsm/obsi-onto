//! A small in-memory set of RDF triples, indexed for the lookups that the app makes.

use std::collections::{HashMap, HashSet};

pub const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
pub const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
pub const RDFS_CLASS: &str = "http://www.w3.org/2000/01/rdf-schema#Class";

/// An IRI or a literal. `Text` has no datatype, as an rdflib `Literal(str)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Term {
    Iri(String),
    Text(String),
    Integer(i64),
    Boolean(bool),
}

impl Term {
    pub fn iri(&self) -> Option<&str> {
        match self {
            Term::Iri(iri) => Some(iri),
            _ => None,
        }
    }
}

/// Each term is stored once; triples and indexes hold term numbers.
#[derive(Default)]
pub struct Graph {
    terms: Vec<Term>,
    ids: HashMap<Term, usize>,
    triples: HashSet<[usize; 3]>,
    /// (subject, predicate) -> objects
    objects: HashMap<(usize, usize), Vec<usize>>,
    /// (predicate, object) -> subjects
    subjects: HashMap<(usize, usize), Vec<usize>>,
}

impl Graph {
    fn intern(&mut self, term: Term) -> usize {
        if let Some(&id) = self.ids.get(&term) {
            return id;
        }
        self.terms.push(term.clone());
        self.ids.insert(term, self.terms.len() - 1);
        self.terms.len() - 1
    }

    fn id(&self, term: &Term) -> Option<usize> {
        self.ids.get(term).copied()
    }

    fn predicate(&self, iri: &str) -> Option<usize> {
        self.id(&Term::Iri(iri.to_string()))
    }

    /// Add a triple once. Adding the same triple again changes nothing, as in a set.
    pub fn add(&mut self, subject: &str, predicate: &str, object: Term) {
        let triple = [
            self.intern(Term::Iri(subject.to_string())),
            self.intern(Term::Iri(predicate.to_string())),
            self.intern(object),
        ];
        if self.triples.insert(triple) {
            let [s, p, o] = triple;
            self.objects.entry((s, p)).or_default().push(o);
            self.subjects.entry((p, o)).or_default().push(s);
        }
    }

    fn lookup<'a>(
        &'a self,
        index: &'a HashMap<(usize, usize), Vec<usize>>,
        key: Option<(usize, usize)>,
    ) -> impl Iterator<Item = &'a Term> + use<'a> {
        key.and_then(|key| index.get(&key))
            .into_iter()
            .flatten()
            .map(|&id| &self.terms[id])
    }

    pub fn objects<'a>(
        &'a self,
        subject: &Term,
        predicate: &str,
    ) -> impl Iterator<Item = &'a Term> + use<'a> {
        let key = self.id(subject).zip(self.predicate(predicate));
        self.lookup(&self.objects, key)
    }

    pub fn subjects<'a>(
        &'a self,
        predicate: &str,
        object: &Term,
    ) -> impl Iterator<Item = &'a Term> + use<'a> {
        let key = self.predicate(predicate).zip(self.id(object));
        self.lookup(&self.subjects, key)
    }

    /// One object of `subject` and `predicate`, as rdflib `Graph.value`.
    pub fn value(&self, subject: &Term, predicate: &str) -> Option<&Term> {
        self.objects(subject, predicate).next()
    }

    /// Every (subject, object) pair of `predicate`.
    pub fn subject_objects<'a>(
        &'a self,
        predicate: &str,
    ) -> impl Iterator<Item = (&'a Term, &'a Term)> + use<'a> {
        let wanted = self.predicate(predicate);
        self.triples
            .iter()
            .filter(move |[_, p, _]| Some(*p) == wanted)
            .map(|[s, _, o]| (&self.terms[*s], &self.terms[*o]))
    }

    pub fn has(&self, subject: &Term, predicate: &str, object: &Term) -> bool {
        match (self.id(subject), self.predicate(predicate), self.id(object)) {
            (Some(s), Some(p), Some(o)) => self.triples.contains(&[s, p, o]),
            _ => false,
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.triples.len()
    }

    #[cfg(test)]
    pub fn triples(&self) -> impl Iterator<Item = [&Term; 3]> {
        self.triples.iter().map(|ids| ids.map(|id| &self.terms[id]))
    }
}
