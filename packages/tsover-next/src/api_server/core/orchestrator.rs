//! `createBuildOrchestrator`: `tsc --build` through the API. The build runs
//! in the stock server with the stock checker, which reports every
//! overloaded operator as an error. A build in which no project needs tsover
//! is the stock server's to run; any other is refused with what to do
//! instead. A project needs tsover, as for `tsc --build`, when one of its
//! files has an operator scope tsover rewrites or it has the
//! `tsover-runtime` declarations; the build reads its files through the
//! client's file system, so the decision does too (see
//! [`Core::needs_tsover`]).

use super::*;

/// What a client does instead of building projects that need tsover.
const INSTEAD: &str = "Build them with tsover's own `tsc --build`.";

/// Projects a build would look at before giving up on the rest: references
/// past it are not followed.
const MOST_PROJECTS: usize = 4096;

/// The package whose declarations make a program need tsover.
const RUNTIME_PACKAGE: &str = "tsover-runtime";

impl Core {
    pub(super) fn build_orchestrator(
        &self,
        up: &dyn Upstream,
        params: Value,
    ) -> Result<Payload, RpcError> {
        if let Some(project) = self.project_needing_tsover(up, &params)? {
            return Err(RpcError::new(format!(
                "tsover: project {project} needs tsover (it has operator scopes or uses \
                 tsover-runtime), and the build orchestrator checks with the stock checker, \
                 which reports every overloaded operator as an error. {INSTEAD}"
            )));
        }
        up.call("createBuildOrchestrator", &params)
    }

    /// The first project of a build (its roots and the projects they
    /// reference) whose program needs tsover, by its config file.
    fn project_needing_tsover(
        &self,
        up: &dyn Upstream,
        params: &Value,
    ) -> Result<Option<String>, RpcError> {
        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map_or_else(|| lock(&self.state).cwd.clone(), str::to_string);
        let mut wave: Vec<String> = params
            .get("rootNames")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|root| config_file(&cwd, root))
            .collect();
        let mut seen: HashSet<String> = HashSet::new();
        while !wave.is_empty() && seen.len() < MOST_PROJECTS {
            wave.retain(|config| seen.insert(Self::key_in(&lock(&self.state), config)));
            if wave.is_empty() {
                break;
            }
            let response =
                json_result(up.call("createSnapshot", &json!({ "openProjects": wave }))?);
            let found = self.programs_of(up, &response);
            if let Some(snapshot) = response.get("snapshot") {
                up.call("release", &json!({ "snapshot": snapshot }))?;
            }
            let (needing, next) = found?;
            if needing.is_some() {
                return Ok(needing);
            }
            wave = next;
        }
        Ok(None)
    }

    /// The first project of a fresh snapshot whose program needs tsover, if
    /// any, and the config files of the projects they reference.
    fn programs_of(
        &self,
        up: &dyn Upstream,
        response: &Value,
    ) -> Result<(Option<String>, Vec<String>), RpcError> {
        let mut references = Vec::new();
        for project in response
            .get("projects")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let names: Vec<String> = json_result(up.call(
                "getSourceFileNames",
                &json!({ "snapshot": response.get("snapshot"), "project": project.get("handle") }),
            )?)
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
            if self.needs_tsover(&names) {
                let config = project.get("configFileName").and_then(Value::as_str);
                return Ok((Some(config.unwrap_or_default().to_string()), Vec::new()));
            }
            let directory = project
                .get("currentDirectory")
                .and_then(Value::as_str)
                .unwrap_or_default();
            references.extend(
                project
                    .pointer("/parsedCommandLine/projectReferences")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|reference| reference.get("path").and_then(Value::as_str))
                    .map(|path| config_file(directory, path)),
            );
        }
        Ok((None, references))
    }
}

impl Core {
    /// Whether a program of the files `names` needs tsover: tsover rewrites
    /// one of them, as it would in the client's snapshots, or one is a
    /// declaration file of [`RUNTIME_PACKAGE`]. Texts are what the server
    /// reads, the answers of the client's `readFile` callback first (see
    /// [`Self::text_of`]).
    fn needs_tsover(&self, names: &[String]) -> bool {
        let (fs, host) = (ClientFs::default(), HostTexts::default());
        let read = |name: &str| {
            let key = Self::key_in(&lock(&self.state), name);
            self.text_of(&fs, &host, &key, name)
        };
        let mut packages = HashMap::new();
        if names
            .iter()
            .any(|name| is_runtime_declaration(name, &read, &mut packages))
        {
            return true;
        }
        let sources: Vec<&String> = names
            .iter()
            .filter(|name| self.is_user_source(name))
            .collect();
        crate::cli::in_parallel(&sources, |name| {
            read(name).is_some_and(|text| self.transform_of(&[], name, &text).is_some())
        })
        .contains(&true)
    }
}

/// Whether `name` is a declaration file of [`RUNTIME_PACKAGE`], as the
/// nearest `package.json` with a name says (one without a name, which only
/// sets `type` for a directory, does not end a package). `packages`
/// remembers the answer for each directory.
fn is_runtime_declaration(
    name: &str,
    read: &impl Fn(&str) -> Option<Arc<str>>,
    packages: &mut HashMap<String, bool>,
) -> bool {
    let lower = name.to_ascii_lowercase();
    if ![".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|extension| lower.ends_with(extension))
    {
        return false;
    }
    let name = name.replace('\\', "/");
    let mut visited = Vec::new();
    let mut found = false;
    let mut directory = name.as_str();
    while let Some((parent, _)) = directory.rsplit_once('/') {
        directory = parent;
        if let Some(&known) = packages.get(directory) {
            found = known;
            break;
        }
        visited.push(directory.to_string());
        let package_name = read(&format!("{directory}/package.json"))
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|package| Some(package.get("name")?.as_str()?.to_string()));
        if let Some(package_name) = package_name {
            found = package_name == RUNTIME_PACKAGE;
            break;
        }
    }
    for directory in visited {
        packages.insert(directory, found);
    }
    found
}

/// The config file a build root or a reference names, as `tsc --build`
/// reads it: a JSON file itself, or the `tsconfig.json` of a directory.
fn config_file(cwd: &str, name: &str) -> String {
    let name = name.replace('\\', "/");
    let path = if paths::root_length(&name) > 0 {
        name
    } else {
        format!("{}/{name}", cwd.trim_end_matches('/'))
    };
    if path.ends_with(".json") {
        path
    } else {
        format!("{}/tsconfig.json", path.trim_end_matches('/'))
    }
}
