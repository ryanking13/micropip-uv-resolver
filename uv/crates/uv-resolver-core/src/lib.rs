//! uv's resolver with host-provided I/O.
//!
//! The host fetches index pages (PEP 691 JSON) and wheel metadata (PEP 658) through
//! [`Fetch`]; everything else runs in uv. Used by the Python extension module
//! (`uv-resolver-py`) and the JS module (`uv-resolver-wasm`), and buildable natively.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use uv_client::{OwnedArchive, SimpleDetailMetadata};
use uv_configuration::{
    BuildOptions, Constraints, DependencyModifiers, NoBinary, NoBuild, TargetTriple,
};
use uv_distribution::ArchiveMetadata;
use uv_distribution_types::{
    BuiltDist, Dist, IndexCapabilities, IndexLocations, IndexMetadata, InstalledDist,
    RequiresPython, ResolvedDist,
};
use uv_git::GitResolver;
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_pep508::{MarkerEnvironment, MarkerEnvironmentBuilder, Requirement};
use uv_platform_tags::{Tags, TagsOptions};
use uv_pypi_types::{
    Conflicts, HashDigest, PypiSimpleDetail, ResolutionMetadata, ResolverMarkerEnvironment,
};
use uv_resolver::{
    AllowedYanks, Exclusions, InMemoryIndex, Manifest, MetadataResponse, OptionsBuilder,
    Preference, Preferences, PythonRequirement, Resolver, ResolverEnvironment,
    ResolverProvider, VersionMap, VersionsResponse,
};
use uv_resolver_types::{MetadataUnavailable, ResolutionGraphNode};
use uv_types::{EmptyInstalledPackages, HashStrategy};

/// Fetches a URL for the resolver: returns the status and the body.
///
/// Called synchronously from the resolver. A host with asynchronous I/O must
/// block here (e.g. suspend with JSPI). An `Err` is treated as a failed fetch.
pub trait Fetch {
    fn fetch(&self, url: &str, accept: &str) -> Result<(u16, Vec<u8>), String>;
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ResolveInput {
    pub requirements: Vec<String>,
    pub python_version: String,
    pub python_platform: String,
    /// Simple JSON API index URL (without the package name). Defaults to PyPI.
    #[serde(default)]
    pub index_url: Option<String>,
    /// Versions to prefer when they satisfy the requirements (e.g. the
    /// versions in the host's lock file).
    #[serde(default)]
    pub preferences: Vec<PinInput>,
}

#[derive(Deserialize)]
pub struct PinInput {
    pub name: String,
    pub version: String,
}

#[derive(Serialize)]
pub struct ResolveOutput {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packages: Option<Vec<PackagePin>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roots: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct PackagePin {
    pub name: String,
    pub version: String,
    pub dependencies: Vec<String>,
    /// The selected wheel, if the package comes from a registry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

struct HostResolverProvider {
    fetch: Arc<dyn Fetch>,
    index_url: String,
    tags: Tags,
    requires_python: RequiresPython,
    allowed_yanks: AllowedYanks,
    build_options: BuildOptions,
    index_locations: IndexLocations,
}

impl HostResolverProvider {
    fn package_url(&self, name: &PackageName) -> String {
        format!("{}/{name}/", self.index_url.trim_end_matches('/'))
    }
}

impl ResolverProvider for HostResolverProvider {
    async fn get_package_versions(
        &self,
        package_name: &PackageName,
        _index: Option<&IndexMetadata>,
    ) -> uv_resolver::PackageVersionsResult {
        let url = self.package_url(package_name);
        let Ok((status, body)) = self.fetch.fetch(&url, "application/vnd.pypi.simple.v1+json") else {
            return Ok(VersionsResponse::NotFound);
        };
        if status == 404 {
            return Ok(VersionsResponse::NotFound);
        }
        if !(200..300).contains(&status) {
            return Ok(VersionsResponse::NotFound);
        }
        let Ok(detail) = serde_json::from_slice::<PypiSimpleDetail>(&body) else {
            return Ok(VersionsResponse::NotFound);
        };
        let Ok(base) = url::Url::parse(&url) else {
            return Ok(VersionsResponse::NotFound);
        };
        let metadata = SimpleDetailMetadata::from_pypi_files(
            detail.files,
            package_name,
            detail.project_status,
            &base,
        );
        let Ok(metadata) = OwnedArchive::from_unarchived(&metadata) else {
            return Ok(VersionsResponse::NotFound);
        };
        let Some(index) = self.index_locations.default_index() else {
            return Ok(VersionsResponse::NoIndex);
        };
        Ok(VersionsResponse::Found(vec![VersionMap::from_simple_metadata(
            metadata,
            package_name,
            index.url().clone(),
            Some(self.tags.clone()),
            self.requires_python.clone(),
            self.allowed_yanks.clone(),
            HashStrategy::default(),
            None,
            None,
            None,
            &self.build_options,
            None,
        )]))
    }

    async fn get_or_build_wheel_metadata(
        &self,
        dist: &Dist,
    ) -> uv_resolver::WheelMetadataResult {
        let Dist::Built(BuiltDist::Registry(dist)) = dist else {
            return Ok(MetadataResponse::Unavailable(MetadataUnavailable::Network(
                reqwest::StatusCode::NOT_IMPLEMENTED,
            )));
        };
        let wheel = dist.best_wheel();
        if wheel.file.dist_info_metadata.is_none() {
            return Ok(MetadataResponse::Unavailable(MetadataUnavailable::Network(
                reqwest::StatusCode::NOT_IMPLEMENTED,
            )));
        }
        let Ok(url) = wheel.file.url.to_url() else {
            return Ok(MetadataResponse::Unavailable(MetadataUnavailable::Network(
                reqwest::StatusCode::BAD_GATEWAY,
            )));
        };
        let metadata_url = format!("{url}.metadata");
        let Ok((status, body)) = self.fetch.fetch(&metadata_url, "text/plain") else {
            return Ok(MetadataResponse::Unavailable(MetadataUnavailable::Network(
                reqwest::StatusCode::BAD_GATEWAY,
            )));
        };
        let status = reqwest::StatusCode::from_u16(status)
            .unwrap_or(reqwest::StatusCode::BAD_GATEWAY);
        if !status.is_success() {
            return Ok(MetadataResponse::Unavailable(MetadataUnavailable::Network(status)));
        }
        match ResolutionMetadata::parse_metadata(&body) {
            Ok(metadata) => Ok(MetadataResponse::Found(ArchiveMetadata::from_metadata23(metadata))),
            Err(error) => Ok(MetadataResponse::Unavailable(
                MetadataUnavailable::InvalidMetadata(Arc::new(error)),
            )),
        }
    }

    async fn get_installed_metadata(
        &self,
        _dist: &InstalledDist,
    ) -> uv_resolver::WheelMetadataResult {
        Ok(MetadataResponse::Unavailable(MetadataUnavailable::Network(
            reqwest::StatusCode::NOT_IMPLEMENTED,
        )))
    }

    fn with_reporter(self, _reporter: Arc<dyn uv_distribution::Reporter>) -> Self {
        self
    }
}

fn resolve_inner(
    request: ResolveInput,
    fetch: Arc<dyn Fetch>,
) -> Result<(Vec<PackagePin>, Vec<String>), String> {
    let target = serde_json::from_value::<TargetTriple>(serde_json::Value::String(
        request.python_platform.clone(),
    ))
    .map_err(|error| error.to_string())?;
    let version = Version::from_str(&format!("{}.0", request.python_version))
        .map_err(|error| error.to_string())?;
    let major_minor = request
        .python_version
        .split_once('.')
        .ok_or_else(|| "python_version must be major.minor".to_string())?;
    let major = major_minor.0.parse::<u8>().map_err(|error| error.to_string())?;
    let minor = major_minor.1.parse::<u8>().map_err(|error| error.to_string())?;
    let base_marker_environment = MarkerEnvironment::try_from(MarkerEnvironmentBuilder {
        implementation_name: "cpython",
        implementation_version: &format!("{}.{}.0", major, minor),
        os_name: "posix",
        platform_machine: "x86_64",
        platform_python_implementation: "CPython",
        platform_release: "",
        platform_system: "Linux",
        platform_version: "",
        python_full_version: &format!("{}.{}.0", major, minor),
        python_version: &request.python_version,
        sys_platform: "linux",
    })
    .map_err(|error| error.to_string())?;
    let marker_environment = target.markers(base_marker_environment);
    let tags = Tags::from_env(
        target.platform(),
        (major, minor),
        "cpython",
        (major, minor),
        TagsOptions {
            manylinux_compatible: target.manylinux_compatible(),
            gil_disabled: false,
            debug_enabled: false,
            is_cross: true,
        },
    )
    .map_err(|error| error.to_string())?;
    let requirements = request
        .requirements
        .iter()
        .map(|requirement| Requirement::from_str(requirement).map(Into::into))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    let environment = ResolverEnvironment::specific(ResolverMarkerEnvironment::from(
        marker_environment.clone(),
    ));
    let preferences = Preferences::from_iter(
        request.preferences.iter().filter_map(|pin| {
            Some(Preference::from_locked(
                PackageName::from_str(&pin.name).ok()?,
                Version::from_str(&pin.version).ok()?,
                None,
                vec![],
            ))
        }),
        &environment,
    );
    let manifest = Manifest::new(
        requirements,
        Constraints::default(),
        DependencyModifiers::default(),
        preferences,
        None,
        BTreeSet::new(),
        Exclusions::default(),
        vec![],
    );
    let requires_python = RequiresPython::greater_than_equal_version(&version);
    let python_requirement =
        PythonRequirement::from_marker_environment(&marker_environment, requires_python.clone());
    let options = OptionsBuilder::new().build();
    let index_locations = IndexLocations::default();
    let provider = HostResolverProvider {
        fetch,
        index_url: request
            .index_url
            .clone()
            .unwrap_or_else(|| "https://pypi.org/simple".to_string()),
        tags: tags.clone(),
        requires_python,
        allowed_yanks: AllowedYanks::from_manifest(&manifest, &environment, options.dependency_mode),
        // Wheels only: sdists can't be built here, and the result must name a wheel.
        build_options: BuildOptions::new(NoBinary::None, NoBuild::All),
        index_locations: index_locations.clone(),
    };
    let index = InMemoryIndex::default();
    let hasher = HashStrategy::default();
    let resolver = Resolver::new_custom_io(
        manifest,
        options,
        &hasher,
        environment,
        &marker_environment,
        Some(tags),
        &python_requirement,
        Conflicts::default(),
        &index,
        &GitResolver::default(),
        &IndexCapabilities::default(),
        &index_locations,
        provider,
        EmptyInstalledPackages,
    );
    let output = futures::executor::block_on(resolver.resolve()).map_err(|error| error.to_string())?;
    let mut packages = BTreeMap::<String, (String, BTreeSet<String>)>::new();
    let mut files = BTreeMap::<String, (Option<String>, String, Option<String>)>::new();
    for (_, distribution) in output.base_dists() {
        packages.insert(
            distribution.name.to_string(),
            (distribution.version.to_string(), BTreeSet::new()),
        );
        if let ResolvedDist::Installable { dist, .. } = &distribution.dist {
            if let Dist::Built(BuiltDist::Registry(registry)) = dist.as_ref() {
                let wheel = registry.best_wheel();
                let url = wheel.file.url.to_url().ok().map(|url| url.to_string());
                let sha256 = wheel
                    .file
                    .hashes
                    .iter()
                    .find(|hash| matches!(hash, HashDigest::Sha256(_)))
                    .map(|hash| hash.digest().to_string());
                files.insert(
                    distribution.name.to_string(),
                    (url, wheel.filename.to_string(), sha256),
                );
            }
        }
    }

    let mut roots = BTreeSet::new();
    for edge in output.graph.edge_indices() {
        let Some((source, target)) = output.graph.edge_endpoints(edge) else {
            continue;
        };
        match (&output.graph[source], &output.graph[target]) {
            (ResolutionGraphNode::Root, ResolutionGraphNode::Dist(target)) => {
                roots.insert(target.name.to_string());
            }
            (ResolutionGraphNode::Dist(source), ResolutionGraphNode::Dist(target))
                if source.name != target.name =>
            {
                let source_name = source.name.to_string();
                if let Some((_, dependencies)) = packages.get_mut(&source_name) {
                    dependencies.insert(target.name.to_string());
                }
            }
            (ResolutionGraphNode::Root, ResolutionGraphNode::Root)
            | (ResolutionGraphNode::Dist(_), ResolutionGraphNode::Root)
            | (ResolutionGraphNode::Dist(_), ResolutionGraphNode::Dist(_)) => {}
        }
    }

    let packages = packages
        .into_iter()
        .map(|(name, (version, dependencies))| {
            let (url, filename, sha256) = match files.remove(&name) {
                Some((url, filename, sha256)) => (url, Some(filename), sha256),
                None => (None, None, None),
            };
            PackagePin {
                name,
                version,
                dependencies: dependencies.into_iter().collect(),
                url,
                filename,
                sha256,
            }
        })
        .collect();
    Ok((packages, roots.into_iter().collect()))
}

/// Resolve `request`, fetching through `fetch`. Errors are reported in the output.
pub fn resolve(request: ResolveInput, fetch: Arc<dyn Fetch>) -> ResolveOutput {
    match resolve_inner(request, fetch) {
        Ok((packages, roots)) => ResolveOutput {
            ok: true,
            packages: Some(packages),
            roots: Some(roots),
            error: None,
        },
        Err(error) => ResolveOutput::error(error),
    }
}

/// [`resolve`] with a JSON request ([`ResolveInput`]) and a JSON result ([`ResolveOutput`]).
pub fn resolve_json(request: &str, fetch: Arc<dyn Fetch>) -> String {
    let output = match serde_json::from_str::<ResolveInput>(request) {
        Ok(request) => resolve(request, fetch),
        Err(error) => ResolveOutput::error(error.to_string()),
    };
    output.to_json()
}

impl ResolveOutput {
    pub fn error(error: String) -> Self {
        Self {
            ok: false,
            packages: None,
            roots: None,
            error: Some(error),
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|error| {
            serde_json::json!({"ok": false, "error": error.to_string()}).to_string()
        })
    }
}
