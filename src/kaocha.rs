//! Map the verified reverse dependency closure to Kaocha suites.
use crate::{deps_edn::Edn, ns_graph::ProjectNsGraph};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Debug, Default, Clone)]
struct Filters {
    focus: BTreeSet<String>,
    skip: BTreeSet<String>,
}

fn items<'a>(ed: &'a Edn, keys: &[&str]) -> &'a [Edn] {
    keys.iter()
        .find_map(|key| ed.map_get(key).and_then(Edn::as_seq))
        .unwrap_or_default()
}

impl Filters {
    fn parse(ed: &Edn) -> Self {
        let symbols = |key: &str| {
            items(ed, &[key, &format!("kaocha.filter/{key}")])
                .iter()
                .filter_map(Edn::as_symbol)
                .map(str::to_owned)
                .collect()
        };
        Self {
            focus: symbols("focus"),
            skip: symbols("skip"),
        }
    }
    fn allows(&self, ns: &str, var: &str) -> bool {
        !self.skip.contains(ns)
            && !self.skip.contains(var)
            && (self.focus.is_empty() || self.focus.contains(ns) || self.focus.contains(var))
    }
}

#[derive(Debug, Clone)]
pub struct Suite {
    pub id: String,
    pub paths: Vec<String>,
    filters: Filters,
}

#[derive(Debug, Default, Clone)]
pub struct Config {
    global: Filters,
    pub suites: Vec<Suite>,
}

#[derive(Debug, Default)]
pub struct Impact {
    pub namespaces: Vec<String>,
    pub suites: BTreeMap<String, BTreeSet<String>>,
    /// Only namespaces needing a restricted test-vars call.
    pub restricted: BTreeMap<String, Vec<String>>,
}

impl Config {
    pub fn parse(ed: &Edn) -> Self {
        let suites = items(ed, &["tests", "kaocha/tests"])
            .iter()
            .enumerate()
            .filter(|(_, s)| s.as_map().is_some())
            .map(|(i, s)| {
                let id = s
                    .map_get("id")
                    .or_else(|| s.map_get("kaocha.testable/id"))
                    .and_then(|v| v.as_keyword().or_else(|| v.as_str()))
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("suite-{}", i + 1));
                let paths = s
                    .map_get("test-paths")
                    .or_else(|| s.map_get("kaocha/test-paths"))
                    .and_then(Edn::as_seq)
                    .map(|xs| {
                        xs.iter()
                            .filter_map(Edn::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_else(|| vec!["test".into()]);
                Suite {
                    id,
                    paths,
                    filters: Filters::parse(s),
                }
            })
            .collect();
        Self {
            global: Filters::parse(ed),
            suites,
        }
    }

    /// A suite-local skip can exclude a namespace from the whole graph only
    /// if every suite skips it. Otherwise selection depends on file paths.
    pub fn excluded_namespaces(&self) -> BTreeSet<String> {
        let common = self
            .suites
            .first()
            .into_iter()
            .flat_map(|first| &first.filters.skip)
            .filter(|ns| {
                self.suites
                    .iter()
                    .all(|suite| suite.filters.skip.contains(*ns))
            });
        self.global
            .skip
            .iter()
            .chain(common)
            .filter(|ns| !ns.contains('/'))
            .cloned()
            .collect()
    }

    pub fn select(
        &self,
        root: &Path,
        graph: &ProjectNsGraph,
        affected: &[String],
        macros: &BTreeSet<String>,
    ) -> Impact {
        if self.suites.is_empty() && self.global.focus.is_empty() && self.global.skip.is_empty() {
            return Impact {
                namespaces: affected.to_vec(),
                ..Impact::default()
            };
        }
        let mut impact = Impact::default();
        for ns in affected {
            let Some(file) = graph.files_by_ns.get(ns) else {
                continue;
            };
            let vars: Vec<_> = file
                .defs
                .values()
                .filter(|d| {
                    matches!(d.kind.as_str(), "deftest" | "defspec") || macros.contains(&d.kind)
                })
                .map(|d| format!("{ns}/{}", d.name))
                .collect();
            let mut selected = BTreeSet::new();
            for var in &vars {
                if !self.global.allows(ns, var) {
                    continue;
                }
                if self.suites.is_empty() {
                    selected.insert(var.clone());
                }
                for suite in &self.suites {
                    if suite
                        .paths
                        .iter()
                        .any(|p| file.path.starts_with(root.join(p)))
                        && suite.filters.allows(ns, var)
                    {
                        impact
                            .suites
                            .entry(suite.id.clone())
                            .or_default()
                            .insert(var.clone());
                        selected.insert(var.clone());
                    }
                }
            }
            if !selected.is_empty() {
                impact.namespaces.push(ns.clone());
                if selected.len() != vars.len() {
                    impact
                        .restricted
                        .insert(ns.clone(), selected.into_iter().collect());
                }
            }
        }
        impact
    }
}
