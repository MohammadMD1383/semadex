//! What pytest and unittest call themselves.

use super::{Graph, Kind};
use crate::imports;
use ruff_db::system::SystemPath;

/// Members and functions that prepare or clean up for tests.
pub const PREPARES: &[&str] = &[
    "setUp", "tearDown", "setUpClass", "tearDownClass", "setUpTestData", "asyncSetUp", "asyncTearDown", "setup_method", "teardown_method", "setup_class",
    "teardown_class", "setUpModule", "tearDownModule", "setup_module", "teardown_module", "setup_function", "teardown_function", "setup", "teardown", "pytestmark",
];

pub fn is_test_file(path: &SystemPath, text: &str) -> bool {
    let name = path.file_name().unwrap_or("");
    let is_named = name.starts_with("test_") || name.ends_with("_test.py") || matches!(name, "tests.py" | "test.py" | "conftest.py");
    is_named || path.parent().is_some_and(|p| p.components().any(|c| matches!(c.as_str(), "tests" | "test" | "testing"))) && !text.contains("def main(")
}

impl Graph {
    /// Tests, and what pytest gives them by the names of their parameters.
    pub(super) fn link_tests(&mut self) {
        let fixtures: Vec<usize> = (0..self.nodes.len()).filter(|n| self.nodes[*n].fixture.is_some()).collect();
        let folder = |g: &Graph, n: usize| g.modules[g.nodes[n].file].path.parent().map(SystemPath::to_path_buf).unwrap_or_default();
        let is_shared = |g: &Graph, n: usize| g.modules[g.nodes[n].file].path.file_name() == Some("conftest.py");
        let shared: Vec<usize> = (0..self.modules.len()).filter(|m| self.modules[*m].path.file_name() == Some("conftest.py")).collect();
        for n in 0..self.nodes.len() {
            let node = &self.nodes[n];
            let is_fixture = node.fixture.is_some();
            let is_test = node.is_test && matches!(node.kind, Kind::Function | Kind::Method);
            if !is_test && !is_fixture && node.kind != Kind::Class && node.kind != Kind::Variable {
                continue;
            }
            let own = folder(self, n);
            // Those in the same file go before those in the nearest `conftest.py`.
            let find = |name: &str| -> Vec<usize> {
                let named = fixtures.iter().copied().filter(|f| *f != n && self.nodes[*f].fixture.as_ref().is_some_and(|x| x.name == name));
                let near = |f: &usize| {
                    if self.nodes[*f].file == self.nodes[n].file {
                        usize::MAX
                    } else if is_shared(self, *f) && own.starts_with(folder(self, *f)) {
                        folder(self, *f).as_str().len() + 1
                    } else {
                        0
                    }
                };
                let all: Vec<usize> = named.collect();
                let best = all.iter().map(near).max().unwrap_or(0);
                all.into_iter().filter(|f| near(f) == best).collect()
            };
            let mut wanted: Vec<usize> = Vec::new();
            if is_test || is_fixture {
                wanted.extend(self.nodes[n].parameters.iter().flat_map(|p| find(p)));
            }
            if self.modules[self.nodes[n].file].is_test {
                wanted.extend(self.strings[n].iter().filter(|s| s.chars().all(|c| c == '_' || c.is_alphanumeric())).flat_map(|s| find(s)));
            }
            if is_test {
                let automatic = fixtures.iter().copied().filter(|f| self.nodes[*f].fixture.as_ref().is_some_and(|x| x.is_automatic));
                wanted.extend(automatic.filter(|f| self.nodes[*f].file == self.nodes[n].file || is_shared(self, *f) && own.starts_with(folder(self, *f))));
                wanted.extend(shared.iter().filter(|m| self.modules[**m].path.parent().is_some_and(|p| own.starts_with(p))).map(|m| self.body(*m)));
                let prepares = |x: &usize| self.nodes[*x].parent.is_none() && PREPARES.contains(&self.nodes[*x].name.as_str());
                wanted.extend(self.modules[self.nodes[n].file].nodes.iter().copied().filter(prepares));
            }
            self.uses[n].extend(wanted);
        }
        // Hooks.
        for m in 0..self.modules.len() {
            let hooks: Vec<usize> = self.modules[m].nodes.iter().copied().filter(|n| self.nodes[*n].kind == Kind::Function && self.nodes[*n].name.starts_with("pytest_")).collect();
            let body = self.body(m);
            self.uses[body].extend(hooks);
        }
        // `super().setUp()` and tests that a class takes from another one.
        for c in 0..self.nodes.len() {
            if self.nodes[c].kind == Kind::Class && self.nodes[c].is_test {
                let own: Vec<String> = self.members(c).map(|m| imports::last(&self.nodes[m].name).to_string()).collect();
                let prepared: Vec<usize> = self.above[c].ours.iter().flat_map(|a| self.members(*a)).filter(|m| {
                    let name = imports::last(&self.nodes[*m].name);
                    PREPARES.contains(&name) && !own.iter().any(|o| o == name)
                }).collect();
                self.uses[c].extend(prepared);
            }
        }
    }
}
