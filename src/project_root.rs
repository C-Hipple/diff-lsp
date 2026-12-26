//! The project root as the editor wrote it and as backends see it.
//!
//! Backends resolve symlinks: rust-analyzer gets its workspace from `cargo
//! metadata`, which reports real paths, and answers nothing for a file it
//! was given through a symlink.  So everything sent to a backend uses the
//! canonical root ([`ProjectRoot::backend`]), and what comes back is moved
//! under the root the editor gave ([`ProjectRoot::given`]) so that the user
//! stays in the path they opened.  Only the root is resolved; diffs name files
//! by their path in the repository, which git doesn't follow symlinks for.

use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use log::warn;
use tower_lsp::lsp_types::{
    GotoDefinitionResponse, Location, LocationLink, PublishDiagnosticsParams, Url,
};

use crate::uri_from_relative_filename;

/// Fixed at startup when it comes from an init file, or by `initialize` when it
/// comes from the client.  Derefs to the given root.
#[derive(Debug, Clone)]
pub struct ProjectRoot {
    startup: Resolved,
    client: OnceLock<Resolved>,
}

#[derive(Debug, Clone)]
struct Resolved {
    given: String,
    backend: String,
}

impl Resolved {
    /// Resolves symlinks anywhere in `given`.  A root that can't be resolved
    /// (it doesn't exist) is used as is.
    fn new(given: &str) -> Self {
        let backend = std::fs::canonicalize(given)
            .ok()
            .and_then(|p| p.into_os_string().into_string().ok())
            .unwrap_or_else(|| {
                warn!("Can't resolve project root {:?}, using it as is", given);
                given.to_string()
            });
        Resolved {
            given: given.to_string(),
            backend,
        }
    }
}

impl Deref for ProjectRoot {
    type Target = String;

    fn deref(&self) -> &String {
        &self.current().given
    }
}

impl ProjectRoot {
    pub fn new(given: &str) -> Self {
        ProjectRoot {
            startup: Resolved::new(given),
            client: OnceLock::new(),
        }
    }

    /// Replaces the startup root.  Only the first call has an effect.
    pub fn set_from_client(&self, root: String) {
        if self.client.set(Resolved::new(&root)).is_err() {
            warn!("The project root is already set");
        }
    }

    fn current(&self) -> &Resolved {
        self.client.get().unwrap_or(&self.startup)
    }

    pub fn given(&self) -> &str {
        &self.current().given
    }

    pub fn backend(&self) -> &str {
        &self.current().backend
    }

    /// The URI backends know a file by, given its path relative to the root.
    pub fn backend_uri(&self, rel_filename: &str) -> Option<Url> {
        uri_from_relative_filename(self.backend().to_string(), rel_filename)
    }

    /// The editor's URI for a backend's `uri`.  Files outside the project keep
    /// theirs, as does everything when the given root has no symlinks.
    pub fn editor_uri(&self, uri: Url) -> Url {
        self.editor_path(&uri)
            .and_then(|path| Url::from_file_path(path).ok())
            .unwrap_or(uri)
    }

    /// Undoes [`Self::editor_uri`], for URIs the editor sends back.
    pub fn to_backend_uri(&self, uri: Url) -> Url {
        uri.to_file_path()
            .ok()
            .and_then(|path| {
                let rel = path.strip_prefix(self.given()).ok()?;
                Url::from_file_path(Path::new(self.backend()).join(rel)).ok()
            })
            .unwrap_or(uri)
    }

    fn editor_path(&self, uri: &Url) -> Option<PathBuf> {
        let given = Path::new(self.given());
        if given == Path::new(self.backend())
            || !given.is_absolute()
            || given.components().any(|c| c == Component::ParentDir)
            || uri.scheme() != "file"
        {
            return None;
        }
        let path = uri.to_file_path().ok()?;
        Some(given.join(path.strip_prefix(self.backend()).ok()?))
    }

    pub fn editor_locations(&self, locs: Vec<Location>) -> Vec<Location> {
        locs.into_iter().map(|l| self.editor_location(l)).collect()
    }

    fn editor_location(&self, loc: Location) -> Location {
        Location {
            uri: self.editor_uri(loc.uri),
            range: loc.range,
        }
    }

    pub fn editor_definition(&self, resp: GotoDefinitionResponse) -> GotoDefinitionResponse {
        match resp {
            GotoDefinitionResponse::Scalar(loc) => {
                GotoDefinitionResponse::Scalar(self.editor_location(loc))
            }
            GotoDefinitionResponse::Array(locs) => {
                GotoDefinitionResponse::Array(self.editor_locations(locs))
            }
            GotoDefinitionResponse::Link(links) => GotoDefinitionResponse::Link(
                links
                    .into_iter()
                    .map(|link| LocationLink {
                        target_uri: self.editor_uri(link.target_uri),
                        ..link
                    })
                    .collect(),
            ),
        }
    }

    pub fn editor_diagnostics(
        &self,
        mut params: PublishDiagnosticsParams,
    ) -> PublishDiagnosticsParams {
        params.uri = self.editor_uri(params.uri);
        let related = params.diagnostics.iter_mut();
        for info in related
            .filter_map(|d| d.related_information.as_mut())
            .flatten()
        {
            info.location.uri = self.editor_uri(info.location.uri.clone());
        }
        params
    }
}
