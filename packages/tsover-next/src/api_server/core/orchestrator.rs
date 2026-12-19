//! `createBuildOrchestrator`: `tsc --build` through the API. The build runs
//! in the stock server with the stock checker, which reports every
//! overloaded operator as an error. A build in which no project needs tsover
//! ([`crate::cli::needs_tsover`], the rule `tsc --build` follows) is the
//! stock server's to run; any other is refused with what to do instead.

use super::*;

/// What a client does instead of building projects that need tsover.
const INSTEAD: &str = "Build them with tsover's own `tsc --build`.";

/// Projects a build would look at before giving up on the rest: references
/// past it are not followed.
const MOST_PROJECTS: usize = 4096;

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
        let mut files = crate::report::Files::new(self.lib_dir.clone());
        while !wave.is_empty() && seen.len() < MOST_PROJECTS {
            wave.retain(|config| seen.insert(Self::key_in(&lock(&self.state), config)));
            if wave.is_empty() {
                break;
            }
            let response =
                json_result(up.call("createSnapshot", &json!({ "openProjects": wave }))?);
            let found = self.programs_of(up, &response, &mut files);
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
        files: &mut crate::report::Files,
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
            if crate::cli::needs_tsover(files, &names) {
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
