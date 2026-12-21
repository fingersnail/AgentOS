//! Regular packages own the search directory of their children. Python code
//! can change sys.path and __file__; neither redirects an already loaded
//! package. Resolve a child *after* running the parent (which can create it).
use super::*;

struct Location {
    path: String,
    package: bool,
}

fn missing(name: &str) -> Exception {
    format!("ModuleNotFoundError: No module named '{name}'").into()
}

impl Vm<'_> {
    fn find_in(&self, root: &str, leaf: &str) -> R<Option<Location>> {
        let root = if root.is_empty() { &self.fs.cwd } else { root };
        // Resolve the common stem once. An unrelated regular file named
        // "pkg" does not preclude "pkg.py". An inaccessible directory must
        // not silently redirect the import to another file.
        let mut path = self.fs.path(&format!("{root}/{leaf}"))?;
        if let Some(mode) = self.fs.dirs.get(&path) {
            if mode & 0o100 == 0 {
                return Err(
                    format!("PermissionError: [Errno 13] Permission denied: '{path}'").into(),
                );
            }
            let stem = path.len();
            path.push_str("/__init__.py");
            if self.fs.is_file(&path) {
                return Ok(Some(Location {
                    path,
                    package: true,
                }));
            }
            path.truncate(stem);
        }
        path.push_str(".py");
        Ok(self.fs.is_file(&path).then_some(Location {
            path,
            package: false,
        }))
    }

    fn find(&self, name: &str) -> R<Option<Location>> {
        if let Some((base, leaf)) = name.rsplit_once('.') {
            let Some(root) = self
                .modules
                .get(base)
                .and_then(|i| self.scopes[*i].package_dir.as_deref())
            else {
                return Ok(None);
            };
            return self.find_in(root, leaf);
        }
        let Seq(_, values) = &self.arena[self.search.id()?] else {
            return Err("TypeError: sys.path must be a list".into());
        };
        for root in values.iter().filter_map(|v| v.string().ok()) {
            if let Some(src) = self.find_in(root, name)? {
                return Ok(Some(src));
            }
        }
        Ok(None)
    }

    fn load(&mut self, name: &str, location: Location) -> R<()> {
        let block = self.parse_path(&location.path)?;
        self.run_module(name, location, &block)
    }

    fn run_module(&mut self, name: &str, location: Location, block: &Block) -> R<()> {
        self.initializing(name, &location.path);
        let caller = self.at;
        let outer = name.rsplit_once('.');
        let package = if location.package {
            name
        } else {
            outer.map_or("", |(p, _)| p)
        };
        let id = self.scopes.len();
        self.scopes.push(Scope {
            package_dir: location.package.then(|| parent(&location.path).to_string()),
            ..Scope::default()
        });
        self.at = id;
        // Publish before evaluation for circular imports. A failed module
        // never becomes an attribute on its parent.
        self.modules.insert(name.into(), id);
        if name == "asyncio" {
            for key in
                "CancelledError Event Semaphore create_task gather get_running_loop sleep _new_loop"
                    .split_whitespace()
            {
                self.define(key, Builtin(format!("asyncio.{key}")));
            }
        }
        self.define("__name__", V::text(name));
        self.define("__package__", V::text(package));
        self.define("__file__", V::text(location.path));
        let result = self.run_top(block);
        self.at = caller;
        if let Err(e) = result {
            self.modules.remove(name);
            return Err(e);
        }
        if let Some((base, attr)) = outer
            && let Some(&parent) = self.modules.get(base)
        {
            self.scopes[parent]
                .vars
                .insert(attr.into(), Module(name.into()));
        }
        Ok(())
    }

    // Process ancestors in order. A parent initializer may create or even
    // import its child, so a preflight lookup of the entire dotted path
    // would be both redundant and incorrect.
    fn parents(&mut self, name: &str) -> R<()> {
        if name.contains('/') || name.split('.').any(str::is_empty) {
            return Err("ModuleNotFoundError: invalid module name".into());
        }
        limited(name.split('.').count(), 32)?;
        for (end, _) in name.match_indices('.') {
            let parent = &name[..end];
            if !self.ensure_import(parent)? {
                return Err(missing(parent));
            }
        }
        Ok(())
    }

    pub(super) fn module_entry<'s>(&mut self, name: &'s str) -> R<(String, &'s str)> {
        self.parents(name)?;
        if !self
            .modules
            .get(name)
            .is_some_and(|&i| self.scopes[i].package_dir.is_some())
        {
            let src = self.find(name)?.ok_or_else(|| missing(name))?;
            if !src.package {
                return Ok((src.path, name.rsplit_once('.').map_or("", |(p, _)| p)));
            }
            self.load(name, src)?;
        }
        let main = format!("{name}.__main__");
        limited(main.split('.').count(), 32)?;
        let src = self.find(&main)?.ok_or_else(|| missing(&main))?;
        if src.package {
            return Err(format!("ImportError: cannot execute package {main}").into());
        }
        Ok((src.path, name))
    }

    // false means the requested module was absent. Preserve errors from
    // permission checks, parsing and module code, including a nested import.
    fn ensure_import(&mut self, m: &str) -> R<bool> {
        let result = self.resolve_import(m);
        self.observed_import(m, &result);
        result
    }
    fn resolve_import(&mut self, m: &str) -> R<bool> {
        if self.modules.contains_key(m) {
            return Ok(true);
        }
        if m == "asyncio" {
            let src = include_str!("../runner.py");
            self.charge(src.len() * 8)?;
            let path = "<native>/asyncio.py";
            let block = self.parse_at(Source::Bundled(path, src))?;
            self.run_module(
                m,
                Location {
                    path: path.into(),
                    package: false,
                },
                &block,
            )?;
        } else if !self.native_module(m) {
            // Standalone scripts retain the system operators if no package
            // exists. An installed module always owns its initialization,
            // including a failed import or an unsatisfied dependency.
            if let Some(src) = self.find(m)? {
                self.load(m, src)?;
            } else {
                return Ok(matches!(m, "numpy" | "pandas"));
            }
        }
        Ok(true)
    }

    pub(super) fn import(&mut self, m: &str) -> R<()> {
        self.parents(m)?;
        if !self.ensure_import(m)? {
            return Err(missing(m));
        }
        Ok(())
    }

    pub(super) fn import_member(&mut self, from: &str, member: &str) -> R<V> {
        self.import(from)?;
        let r = self.resolve_member(from, member);
        if self.audit.is_some() {
            self.observed_attr(serde_json::json!(["module", from]), member, &r);
        }
        r
    }
    fn resolve_member(&mut self, from: &str, member: &str) -> R<V> {
        if let Some(value) = self.module_attr(from, member)? {
            return Ok(value);
        }
        if self
            .modules
            .get(from)
            .is_some_and(|&i| self.scopes[i].package_dir.is_some())
        {
            let child = format!("{from}.{member}");
            limited(child.split('.').count(), 32)?;
            if !member.contains(['.', '/']) && self.ensure_import(&child)? {
                return Ok(Module(child));
            }
        }
        Err(format!("ImportError: cannot import name '{member}' from '{from}'").into())
    }
}
