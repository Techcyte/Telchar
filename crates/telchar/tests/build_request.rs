//! Tests build request contracts and failure boundaries, including admits each system from the individual backend fleet.

use std::collections::BTreeSet;
use std::io;
use std::time::Duration;

use sha2::Digest;

use nix_worker_protocol::{
    ProtocolSessionLimits, WorkerReader, write_worker_byte_string, write_worker_integer,
};
use telchar::backend::{BackendKind, BackendTarget};
use telchar::build::BuildRequest;

#[path = "build_request/cache_boundary.rs"]
mod cache_boundary;

#[path = "build_request/graph.rs"]
mod graph;
#[path = "build_request/substitution.rs"]
mod substitution;

#[allow(dead_code)]
#[path = "../../../tests/telemetry/collector.rs"]
mod collector;

#[test]
fn admits_stored_request_with_store_builder() {
    let builder = "/nix/store/jnyfsf2mp08d1xyz2m72ic2vz2kcx0sd-bash-5.3p9/bin/bash";
    let path = b"/nix/store/rqi0f0qb26ipr9px62j1fcm6b9pjmlh8-tc-2026.11.2+main--366e6c92.drv";
    let contents = format!(
        "Derive([(\"out\",\"/nix/store/svad70p4aqq5xg43mj0790a85blv5fa9-tc-2026.11.2+main--366e6c92\",\"\",\"\")],[],[],\"x86_64-linux\",\"{builder}\",[],[(\"builder\",\"{builder}\"),(\"name\",\"tc-2026.11.2+main--366e6c92\"),(\"out\",\"/nix/store/svad70p4aqq5xg43mj0790a85blv5fa9-tc-2026.11.2+main--366e6c92\"),(\"system\",\"x86_64-linux\")])"
    );
    let contents = contents
        .replace(&format!("(\"builder\",\"{builder}\"),"), "")
        .replace("(\"name\",\"tc-2026.11.2+main--366e6c92\"),", "")
        .replace(",(\"system\",\"x86_64-linux\")", "");
    BuildRequest::from_stored_derivation(path, contents.as_bytes(), &backends("x86_64-linux", &[]))
        .unwrap();
    for (key, value) in [
        ("system", "aarch64-linux"),
        ("builder", "/bin/false"),
        ("name", "different"),
    ] {
        let conflicting =
            contents.replace("[(\"out\",", &format!("[(\"{key}\",\"{value}\"),(\"out\","));
        assert!(
            BuildRequest::from_stored_derivation(
                path,
                conflicting.as_bytes(),
                &backends("x86_64-linux", &[])
            )
            .is_err()
        );
    }
}

#[test]
fn loads_classic_stored_derivation_into_build_request() {
    let derivation = br#"Derive([("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract","","")],[],["/nix/store/22222222222222222222222222222222-input"],"x86_64-linux","/bin/sh",["-c","printf value > \"$out\""],[("builder","/bin/sh"),("name","telchar-build-derivation-contract"),("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"),("system","x86_64-linux")])"#;
    let request = BuildRequest::from_stored_derivation(
        drv_path(),
        derivation,
        &backends("x86_64-linux", &[]),
    )
    .expect("stored derivation admits");

    assert_eq!(request.derivation_path(), drv_path());
    assert_eq!(
        request.expected_outputs(),
        &[(b"out".to_vec(), output_path().to_vec())]
    );
    assert_eq!(
        request.input_sources(),
        &[b"/nix/store/22222222222222222222222222222222-input".to_vec()]
    );
    assert_eq!(request.system(), "x86_64-linux");
    assert_eq!(request.builder(), b"/bin/sh");
}

#[test]
fn stored_request_loads_dependencies_without_realizing_outputs() {
    let Ok(uri) = std::env::var("TELCHAR_WORKER_TEST_STORE_URI") else {
        let output = std::process::Command::new("bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/worker-store.sh"
            ))
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "stored_request_loads_dependencies_without_realizing_outputs",
                "--test-threads=1",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty(), "{output:?}");
        return;
    };
    let expression = r#"
        let
          dependency = derivation {
            name = "telchar-stored-dependency";
            system = builtins.currentSystem;
            builder = "/bin/sh";
            args = [ "-c" "printf dependency > $out" ];
          };
        in derivation {
          name = "telchar-stored-root";
          system = builtins.currentSystem;
          builder = "/bin/sh";
          args = [ "-c" "cat $dependency > $out" ];
          inherit dependency;
        }
    "#;
    let root = tempfile::tempdir().unwrap();
    let output = std::process::Command::new("nix-instantiate")
        .arg("--add-root")
        .arg(root.path().join("derivation"))
        .args(["--store", &uri, "--builders", "", "--expr", expression])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let derivation = std::fs::canonicalize(root.path().join("derivation")).unwrap();
    let endpoint = telchar::store::GatewayStoreEndpoint::parse(&uri).unwrap();
    let mut backend = telchar::store::export::GatewayStoreExportBackend::new(endpoint);
    let request = BuildRequest::load_stored(
        &derivation,
        &mut backend,
        &backends(&format!("{}-linux", std::env::consts::ARCH), &[]),
    )
    .unwrap();
    let dependency = request
        .input_sources()
        .iter()
        .find(|path| path.ends_with(b"-telchar-stored-dependency"))
        .expect("dependency output is retained as a root input");
    assert!(!std::path::Path::new(std::str::from_utf8(dependency).unwrap()).exists());
    assert!(
        request.expected_outputs().iter().all(|(_, path)| {
            !std::path::Path::new(std::str::from_utf8(path).unwrap()).exists()
        })
    );
    let mut wire = Vec::new();
    write_worker_integer(&mut wire, 36);
    write_worker_byte_string(&mut wire, request.derivation_path());
    write_worker_integer(&mut wire, request.output_authorities().len() as u64);
    for output in request.output_authorities() {
        for value in [
            output.name(),
            output.path(),
            output.hash_algorithm(),
            output.hash(),
        ] {
            write_worker_byte_string(&mut wire, value);
        }
    }
    let sources = request
        .input_sources()
        .iter()
        .filter(|path| !path.ends_with(b".drv"))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    write_worker_integer(&mut wire, sources.len() as u64);
    for source in sources {
        write_worker_byte_string(&mut wire, &source);
    }
    write_worker_byte_string(&mut wire, request.system().as_bytes());
    write_worker_byte_string(&mut wire, request.builder());
    write_worker_integer(&mut wire, request.arguments().len() as u64);
    for argument in request.arguments() {
        write_worker_byte_string(&mut wire, argument);
    }
    write_worker_integer(&mut wire, request.environment().len() as u64);
    for (key, value) in request.environment() {
        write_worker_byte_string(&mut wire, key);
        write_worker_byte_string(&mut wire, value);
    }
    write_worker_integer(&mut wire, 0);
    let worker =
        BuildRequest::from_worker_request(&decode_wire(wire), &backends(request.system(), &[]))
            .unwrap();
    assert_eq!(
        request.shared_build_digest(),
        worker.shared_build_digest(),
        "stored and resolved worker admission must identify the same dependency build"
    );
}

#[test]
fn rejects_extended_input_derivation_tuples() {
    let derivation = br#"Derive([("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract","","")],[("/nix/store/33333333333333333333333333333333-dependency.drv",["out"],"unknown-extension")],[],"x86_64-linux","/bin/sh",[],[("builder","/bin/sh"),("name","telchar-build-derivation-contract"),("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"),("system","x86_64-linux")])"#;
    let error = BuildRequest::from_stored_derivation(
        drv_path(),
        derivation,
        &backends("x86_64-linux", &[]),
    )
    .expect_err("unknown input derivation tuple fields reject");

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        "stored derivation parse failed: unsupported stored derivation input derivation tuple width 3; expected exactly 2 fields"
    );
}

#[test]
fn stored_derivation_inputs_include_direct_builder_dependencies() {
    let derivation = br#"Derive([("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract","","")],[("/nix/store/33333333333333333333333333333333-dependency.drv",["out"])],["/nix/store/22222222222222222222222222222222-input"],"x86_64-linux","/nix/store/44444444444444444444444444444444-bash/bin/bash",[],[("builder","/nix/store/44444444444444444444444444444444-bash/bin/bash"),("name","telchar-build-derivation-contract"),("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"),("system","x86_64-linux")])"#;
    let request = BuildRequest::from_stored_derivation(
        drv_path(),
        derivation,
        &backends("x86_64-linux", &[]),
    )
    .expect("stored derivation admits");

    assert_eq!(
        request.input_sources(),
        &[
            b"/nix/store/22222222222222222222222222222222-input".to_vec(),
            b"/nix/store/33333333333333333333333333333333-dependency.drv".to_vec(),
            b"/nix/store/44444444444444444444444444444444-bash".to_vec(),
        ]
    );
}

#[test]
fn loads_registered_derivation_through_store_export() {
    use std::path::{Path, PathBuf};
    use telchar::store::export::{StoreExportBackend, StoreExportRequest};
    use telchar::store::promotion::RegisteredPathInfo;

    struct Backend {
        nar: Vec<u8>,
        metadata: RegisteredPathInfo,
    }
    impl StoreExportBackend for Backend {
        fn store_uri(&self) -> &str {
            "fixture"
        }
        fn query_path_info(&mut self, _path: &Path) -> io::Result<RegisteredPathInfo> {
            Ok(self.metadata.clone())
        }
        fn export_nar(
            &mut self,
            _request: &StoreExportRequest,
            _nar_size: u64,
            sink: &mut dyn io::Write,
        ) -> io::Result<()> {
            sink.write_all(&self.nar)
        }
    }

    let contents = br#"Derive([("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract","","")],[],[],"x86_64-linux","/bin/sh",[],[("builder","/bin/sh"),("name","telchar-build-derivation-contract"),("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"),("system","x86_64-linux")])"#;
    let nar = regular_nar(contents);
    let mut backend = Backend {
        metadata: RegisteredPathInfo {
            path: PathBuf::from(std::str::from_utf8(drv_path()).unwrap()),
            nar_hash: sha2::Sha256::digest(&nar).into(),
            nar_size: nar.len() as u64,
            references: Vec::new(),
            deriver: None,
            content_address: None,
            signatures: Vec::new(),
        },
        nar,
    };

    let request = BuildRequest::load_stored(
        Path::new(std::str::from_utf8(drv_path()).unwrap()),
        &mut backend,
        &backends("x86_64-linux", &[]),
    )
    .expect("registered derivation loads");
    assert_eq!(request.derivation_path(), drv_path());
    let builder = b"/nix/store/44444444444444444444444444444444-bash";
    let contents = std::str::from_utf8(contents).unwrap().replace(
        "/bin/sh",
        "/nix/store/44444444444444444444444444444444-bash/bin/bash",
    );
    backend.nar = regular_nar(contents.as_bytes());
    backend.metadata.nar_hash = sha2::Sha256::digest(&backend.nar).into();
    backend.metadata.nar_size = backend.nar.len() as u64;
    let request = BuildRequest::load_stored(
        Path::new(std::str::from_utf8(drv_path()).unwrap()),
        &mut backend,
        &backends("x86_64-linux", &[]),
    )
    .unwrap();
    assert!(
        request.input_sources().iter().any(|path| path == builder),
        "full stored loader retains store-resident builder"
    );
}

#[test]
fn loads_selected_input_derivation_outputs() {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use telchar::store::export::{StoreExportBackend, StoreExportRequest};
    use telchar::store::promotion::RegisteredPathInfo;

    struct Backend {
        nars: BTreeMap<PathBuf, Vec<u8>>,
        built: Vec<Vec<u8>>,
        exports: Vec<PathBuf>,
    }
    struct Roots(std::sync::Arc<std::sync::Mutex<BTreeSet<Vec<u8>>>>);
    impl telchar::store::export::TemporaryRoots for Roots {
        fn retain(&mut self, path: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().insert(path.to_vec());
            Ok(())
        }
    }
    impl StoreExportBackend for Backend {
        fn store_uri(&self) -> &str {
            "fixture"
        }
        fn build_paths_with_results(&mut self, targets: &[Vec<u8>]) -> io::Result<()> {
            self.built.extend_from_slice(targets);
            Ok(())
        }
        fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo> {
            let nar = self
                .nars
                .get(path)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing fixture path"))?;
            Ok(RegisteredPathInfo {
                signatures: Vec::new(),
                path: path.to_path_buf(),
                nar_hash: sha2::Sha256::digest(nar).into(),
                nar_size: nar.len() as u64,
                references: Vec::new(),
                deriver: None,
                content_address: None,
            })
        }
        fn export_nar(
            &mut self,
            request: &StoreExportRequest,
            _nar_size: u64,
            sink: &mut dyn io::Write,
        ) -> io::Result<()> {
            self.exports.push(request.path.clone());
            sink.write_all(
                self.nars.get(&request.path).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "missing fixture NAR")
                })?,
            )
        }
    }

    let dependency_path =
        PathBuf::from("/nix/store/33333333333333333333333333333333-dependency.drv");
    let dependency_output = b"/nix/store/55555555555555555555555555555555-dependency";
    let root = br#"Derive([("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract","","")],[("/nix/store/33333333333333333333333333333333-dependency.drv",["out"])],[],"x86_64-linux","/bin/sh",[],[("builder","/bin/sh"),("name","telchar-build-derivation-contract"),("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"),("system","x86_64-linux")])"#;
    let dependency = br#"Derive([("out","/nix/store/55555555555555555555555555555555-dependency","","")],[],[],"x86_64-linux","/bin/sh",[],[("builder","/bin/sh"),("name","dependency"),("out","/nix/store/55555555555555555555555555555555-dependency"),("system","x86_64-linux")])"#;
    let root_path = PathBuf::from(std::str::from_utf8(drv_path()).unwrap());
    let mut backend = Backend {
        nars: BTreeMap::from([
            (root_path.clone(), regular_nar(root)),
            (dependency_path.clone(), regular_nar(dependency)),
        ]),
        built: Vec::new(),
        exports: Vec::new(),
    };
    let mut roots = Roots(Default::default());

    let request =
        BuildRequest::load_stored(&root_path, &mut backend, &backends("x86_64-linux", &[]))
            .expect("stored derivation and selected dependency output load");

    assert!(
        backend.built.is_empty(),
        "loading must not execute daemon builds"
    );
    backend.exports.clear();
    let builds = BuildRequest::load_stored_builds(
        &root_path,
        &mut backend,
        &mut roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
    )
    .expect("cold graph loads");
    assert!(
        !roots
            .0
            .lock()
            .unwrap()
            .contains(dependency_output.as_slice()),
        "missing output must not acquire a future-output root"
    );
    assert_eq!(
        backend.exports,
        vec![root_path.clone(), dependency_path.clone()],
        "each immutable derivation exports once per graph admission"
    );
    assert_eq!(
        builds
            .iter()
            .map(|build| build.derivation_path())
            .collect::<Vec<_>>(),
        vec![dependency_path.as_os_str().as_encoded_bytes(), drv_path()]
    );
    assert!(
        request
            .input_sources()
            .iter()
            .any(|path| path.as_slice() == dependency_output)
    );
    backend.nars.insert(
        std::path::PathBuf::from(std::str::from_utf8(dependency_output).unwrap()),
        regular_nar(b"dependency"),
    );
    let builds = BuildRequest::load_stored_builds(
        &root_path,
        &mut backend,
        &mut roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
    )
    .unwrap();
    assert_eq!(
        builds.len(),
        1,
        "registered selected output skips dependency execution"
    );
    assert!(
        roots
            .0
            .lock()
            .unwrap()
            .contains(dependency_output.as_slice()),
        "valid selected output remains retained during graph admission"
    );
    backend.nars.remove(std::path::Path::new(
        std::str::from_utf8(dependency_output).unwrap(),
    ));
    let cyclic = std::str::from_utf8(dependency).unwrap().replacen(
        "],[],[]",
        &format!(
            "],[(\"{}\",[\"out\"])],[]",
            std::str::from_utf8(drv_path()).unwrap()
        ),
        1,
    );
    backend
        .nars
        .insert(dependency_path.clone(), regular_nar(cyclic.as_bytes()));
    let error = BuildRequest::load_stored_builds(
        &root_path,
        &mut backend,
        &mut roots,
        &backends("x86_64-linux", &[]),
        Default::default(),
    )
    .unwrap_err();
    assert_eq!(
        telchar::build::stored_load_failure_phase(&error),
        Some(telchar::build::StoredLoadFailurePhase::DependencyCycle)
    );
}

#[test]
fn classifies_missing_dependency_without_backend_payload() {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use telchar::store::export::{StoreExportBackend, StoreExportRequest};
    use telchar::store::promotion::RegisteredPathInfo;

    struct Backend {
        nars: BTreeMap<PathBuf, Vec<u8>>,
    }
    impl StoreExportBackend for Backend {
        fn store_uri(&self) -> &str {
            "fixture"
        }
        fn build_paths_with_results(&mut self, _targets: &[Vec<u8>]) -> io::Result<()> {
            Err(telchar::store::export::dependency_realization_error(
                nix_worker_protocol::BuildPathsFailurePhase::Target,
            ))
        }
        fn query_path_info(&mut self, path: &Path) -> io::Result<RegisteredPathInfo> {
            let nar = self.nars.get(path).ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "sensitive fixture payload")
            })?;
            Ok(RegisteredPathInfo {
                signatures: Vec::new(),
                path: path.to_path_buf(),
                nar_hash: sha2::Sha256::digest(nar).into(),
                nar_size: nar.len() as u64,
                references: Vec::new(),
                deriver: None,
                content_address: None,
            })
        }
        fn export_nar(
            &mut self,
            request: &StoreExportRequest,
            _nar_size: u64,
            sink: &mut dyn io::Write,
        ) -> io::Result<()> {
            sink.write_all(self.nars.get(&request.path).expect("fixture NAR exists"))
        }
    }

    let root_path = PathBuf::from(std::str::from_utf8(drv_path()).unwrap());
    let root = br#"Derive([("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract","","")],[("/nix/store/33333333333333333333333333333333-dependency.drv",["out"])],[],"x86_64-linux","/bin/sh",[],[("builder","/bin/sh"),("name","telchar-build-derivation-contract"),("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"),("system","x86_64-linux")])"#;
    let mut backend = Backend {
        nars: BTreeMap::from([(root_path.clone(), regular_nar(root))]),
    };

    let error = BuildRequest::load_stored(&root_path, &mut backend, &backends("x86_64-linux", &[]))
        .expect_err("dependency export fails");

    assert_eq!(
        telchar::build::stored_load_failure_phase(&error),
        Some(telchar::build::StoredLoadFailurePhase::DependencyExport)
    );
    assert_eq!(telchar::build::stored_load_dependency_phase(&error), None);
    assert!(!error.to_string().contains("sensitive fixture payload"));
}

#[test]
fn rejects_malformed_or_dynamic_stored_derivations() {
    for derivation in [
        b"Derive([)".as_slice(),
        br#"DrvWithVersion("xp-dyn-drv",Derive([],[],[],"x86_64-linux","/bin/sh",[],[]))"#,
    ] {
        assert!(
            BuildRequest::from_stored_derivation(
                drv_path(),
                derivation,
                &backends("x86_64-linux", &[]),
            )
            .is_err()
        );
    }
}

#[test]
fn admits_builtin_fetch_without_changing_derivation_identity() {
    for system in ["x86_64-linux", "aarch64-linux"] {
        let targets = backends(system, &["kvm"]);
        let worker = builtin_request("builtin:fetchurl", "kvm", true);
        let request = BuildRequest::from_worker_request(&worker, &targets)
            .expect("fixed-output builtin fetch admits on worker architecture");
        assert_eq!(request.system(), "builtin");
        assert_eq!(request.builder(), b"builtin:fetchurl");
        assert_eq!(request.derivation_path(), worker.drv_path());
        assert_eq!(request.environment(), worker.environment());
        assert_eq!(
            request.output_authorities()[0].hash(),
            worker.outputs()[0].hash()
        );
        assert_eq!(request.required_system_features(), ["kvm"]);
        let selected = telchar::backend::select_backend(&targets, request.system(), &["kvm"])
            .expect("builtin fetch selects eligible worker");
        assert_eq!(selected.system(), system);
        let restored: BuildRequest =
            serde_json::from_slice(&serde_json::to_vec(&request).unwrap()).unwrap();
        restored.validate_for_execution().unwrap();
        assert_eq!(restored, request);
        assert_eq!(restored.shared_build_key(), request.shared_build_key());
        assert_eq!(
            telchar::nomad::protocol::BuildSpecification::from(&request).system,
            "builtin"
        );
    }
}

#[test]
fn loads_builtin_fetch_from_stored_derivation() {
    let derivation = br#"Derive([("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract","sha256","0000000000000000000000000000000000000000000000000000000000000000")],[],[],"builtin","builtin:fetchurl",[],[("builder","builtin:fetchurl"),("name","telchar-build-derivation-contract"),("out","/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"),("system","builtin")])"#;
    let request = BuildRequest::from_stored_derivation(
        drv_path(),
        derivation,
        &backends("aarch64-linux", &[]),
    )
    .expect("stored builtin fetch admits");
    let worker = BuildRequest::from_worker_request(
        &builtin_request("builtin:fetchurl", "", true),
        &backends("aarch64-linux", &[]),
    )
    .expect("worker builtin fetch admits");
    assert_eq!(
        request.trivial_reason(),
        Some(telchar::build::TrivialBuildReason::Builtin)
    );
    assert_eq!(
        worker.trivial_reason(),
        Some(telchar::build::TrivialBuildReason::Builtin)
    );
    assert_eq!(request.output_authorities(), worker.output_authorities());
    assert_eq!(request.system(), worker.system());
    assert_eq!(request.builder(), worker.builder());
}

#[test]
fn builtin_fetch_preserves_backend_feature_eligibility() {
    let targets = backends("aarch64-linux", &["kvm"]);
    assert!(
        BuildRequest::from_worker_request(
            &builtin_request("builtin:fetchurl", "big-parallel", true),
            &targets
        )
        .is_err()
    );
    let targets = [targets[0].clone().with_mandatory_features(["kvm"]).unwrap()];
    assert!(
        BuildRequest::from_worker_request(&builtin_request("builtin:fetchurl", "", true), &targets)
            .is_err()
    );
}

#[test]
fn rejects_unsupported_builtin_builders_and_fetch_without_hash() {
    for (builder, fixed) in [
        ("builtin:unknown", true),
        ("builtin:buildenv", true),
        ("builtin:unpack-channel", true),
        ("builtin:fetchurl", false),
        ("/bin/sh", true),
    ] {
        let error = BuildRequest::from_worker_request(
            &builtin_request(builder, "", fixed),
            &backends("x86_64-linux", &[]),
        )
        .expect_err("unsupported builtin request rejects");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            if builder == "builtin:fetchurl" {
                "unsupported builtin fetch output authority"
            } else {
                "unsupported builtin derivation builder"
            }
        );
    }
}

fn builtin_request(
    builder: &str,
    features: &str,
    fixed: bool,
) -> nix_worker_protocol::BuildDerivationRequest {
    let mut wire = Vec::new();
    write_worker_integer(&mut wire, 36);
    write_worker_byte_string(&mut wire, drv_path());
    write_worker_integer(&mut wire, 1);
    for value in [
        b"out".as_slice(),
        output_path(),
        if fixed { b"sha256" } else { b"" },
        if fixed {
            b"0000000000000000000000000000000000000000000000000000000000000000"
        } else {
            b""
        },
    ] {
        write_worker_byte_string(&mut wire, value);
    }
    write_worker_integer(&mut wire, 0);
    write_worker_byte_string(&mut wire, b"builtin");
    write_worker_byte_string(&mut wire, builder.as_bytes());
    write_worker_integer(&mut wire, 0);
    write_worker_integer(&mut wire, 5);
    for (name, value) in [
        ("builder", builder.as_bytes()),
        ("name", b"telchar-build-derivation-contract".as_slice()),
        ("out", output_path()),
        ("system", b"builtin".as_slice()),
        ("requiredSystemFeatures", features.as_bytes()),
    ] {
        write_worker_byte_string(&mut wire, name.as_bytes());
        write_worker_byte_string(&mut wire, value);
    }
    write_worker_integer(&mut wire, 0);
    decode_wire(wire)
}

#[test]
fn rejects_worker_request_without_outputs() {
    let worker = decode_wire(build_request_wire_without_outputs());

    let error = BuildRequest::from_worker_request(&worker, &backends("x86_64-linux", &[]))
        .expect_err("worker request without outputs rejects");

    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn admits_each_system_from_the_individual_backend_fleet() {
    let backends = [
        BackendTarget::new("ssh-amd64", BackendKind::StaticSsh, "x86_64-linux", ["kvm"])
            .expect("amd64 backend parses"),
        BackendTarget::new(
            "ssh-arm64",
            BackendKind::StaticSsh,
            "aarch64-linux",
            ["big-parallel"],
        )
        .expect("arm64 backend parses"),
    ];

    let amd64 = BuildRequest::from_worker_request(
        &decode_request_with_system_and_features("x86_64-linux", "kvm"),
        &backends,
    )
    .expect("amd64 request admits");
    let arm64 = BuildRequest::from_worker_request(
        &decode_request_with_system_and_features("aarch64-linux", "big-parallel"),
        &backends,
    )
    .expect("arm64 request admits");

    assert_eq!(amd64.system(), "x86_64-linux");
    assert_eq!(arm64.system(), "aarch64-linux");
}

#[test]
fn rejects_features_that_exist_only_as_a_cross_backend_union() {
    let backends = [
        BackendTarget::new("first", BackendKind::StaticSsh, "x86_64-linux", ["kvm"])
            .expect("first backend parses"),
        BackendTarget::new(
            "second",
            BackendKind::Nomad,
            "x86_64-linux",
            ["big-parallel"],
        )
        .expect("second backend parses"),
    ];
    let worker = decode_request_with_system_and_features("x86_64-linux", "kvm big-parallel");

    assert_eq!(
        BuildRequest::from_worker_request(&worker, &backends)
            .expect_err("cross-backend feature union rejects")
            .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn normalizes_build_derivation_request_without_backend_objects() {
    let worker = decode_build_derivation_request("x86_64-linux", 0);
    let backends = backends("x86_64-linux", &[]);

    let request = BuildRequest::from_worker_request(&worker, &backends)
        .expect("BuildDerivation request is admitted");

    assert!(
        request
            .derivation_path()
            .ends_with(b"-telchar-build-derivation-contract.drv")
    );
    assert_eq!(request.expected_outputs().len(), 1);
    assert_eq!(request.expected_outputs()[0].0, b"out");
    assert_eq!(request.system(), "x86_64-linux");
    assert_eq!(request.builder(), b"/bin/sh");
    assert_eq!(request.arguments().len(), 2);
    assert_eq!(request.environment().len(), 4);
    assert!(request.required_system_features().is_empty());
    assert!(request.input_sources().is_empty());
}

#[test]
fn preserves_bounded_required_system_features() {
    let worker = decode_request_with_features("kvm big-parallel");
    let backends = backends("x86_64-linux", &["kvm", "big-parallel"]);

    let request = BuildRequest::from_worker_request(&worker, &backends)
        .expect("required features are admitted");

    assert_eq!(request.required_system_features(), ["big-parallel", "kvm"]);
}

#[test]
fn rejects_unsupported_or_malformed_required_system_features() {
    let backends = backends("x86_64-linux", &["kvm"]);

    for features in ["benchmark", "kvm kvm", "kvm feature/unsafe"] {
        let worker = decode_request_with_features(features);
        assert_eq!(
            BuildRequest::from_worker_request(&worker, &backends)
                .expect_err("invalid required features must fail")
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[test]
fn preserves_fixed_output_authority_in_shared_build_identity() {
    let backends = backends("x86_64-linux", &[]);
    let first = BuildRequest::from_worker_request(
        &decode_request_with_hash(
            b"sha256",
            b"0000000000000000000000000000000000000000000000000000000000000000",
        ),
        &backends,
    )
    .expect("flat fixed-output request admits");
    let second = BuildRequest::from_worker_request(
        &decode_request_with_hash(
            b"r:sha256",
            b"0000000000000000000000000000000000000000000000000000000000000000",
        ),
        &backends,
    )
    .expect("recursive fixed-output request admits");

    assert_eq!(first.output_authorities().len(), 1);
    assert_eq!(first.output_authorities()[0].hash_algorithm(), b"sha256");
    assert_eq!(
        first.output_authorities()[0]
            .expected_content_address()
            .as_deref(),
        Some("fixed:sha256:0000000000000000000000000000000000000000000000000000")
    );
    assert_eq!(
        second.output_authorities()[0]
            .expected_content_address()
            .as_deref(),
        Some("fixed:r:sha256:0000000000000000000000000000000000000000000000000000")
    );
    assert_ne!(first.shared_build_key(), second.shared_build_key());
}

#[test]
fn equivalent_requests_have_the_same_shared_build_key() {
    let backends = backends("x86_64-linux", &[]);
    let first = BuildRequest::from_worker_request(
        &decode_build_derivation_request("x86_64-linux", 0),
        &backends,
    )
    .expect("first request admits");
    let second = BuildRequest::from_worker_request(
        &decode_build_derivation_request("x86_64-linux", 0),
        &backends,
    )
    .expect("second request admits");

    assert_eq!(first.shared_build_key(), second.shared_build_key());
    assert_eq!(first.shared_build_key().len(), drv_path().len() + 1 + 64);
}

#[test]
fn admitted_semantic_difference_changes_shared_build_key() {
    let backends = backends("x86_64-linux", &[]);
    let first = BuildRequest::from_worker_request(
        &decode_build_derivation_request("x86_64-linux", 0),
        &backends,
    )
    .expect("first request admits");
    let second = BuildRequest::from_worker_request(
        &decode_request_with_command("printf different > $out"),
        &backends,
    )
    .expect("second request admits");

    assert_ne!(first.shared_build_key(), second.shared_build_key());
}

#[test]
fn rejects_system_mismatch_before_execution() {
    let worker = decode_build_derivation_request("aarch64-linux", 0);
    let backends = backends("x86_64-linux", &[]);

    let error = BuildRequest::from_worker_request(&worker, &backends)
        .expect_err("mismatched system must fail admission");

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn structured_fixed_output_request_without_metadata_environment_is_admitted() {
    let worker = decode_wire(build_structured_fixed_output_request());
    let backends = backends("x86_64-linux", &[]);

    let request = BuildRequest::from_worker_request(&worker, &backends)
        .expect("structured attributes do not duplicate derivation metadata in the environment");

    assert_eq!(
        request.expected_outputs(),
        &[(b"out".to_vec(), output_path().to_vec())]
    );
    assert_eq!(request.output_authorities()[0].hash_algorithm(), b"sha256");
    request
        .validate_for_execution()
        .expect("admitted structured request is executable");
}

#[test]
fn rejects_output_environment_mismatch() {
    let worker = decode_request(
        "x86_64-linux",
        b"/nix/store/22222222222222222222222222222222-different-output",
        0,
    );
    let backends = backends("x86_64-linux", &[]);

    assert_eq!(
        BuildRequest::from_worker_request(&worker, &backends)
            .expect_err("output environment mismatch must fail")
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn rejects_non_normal_build_modes() {
    for mode in [1, 2] {
        let wire = build_request_wire("x86_64-linux", output_path(), mode);
        let mut reader = WorkerReader::new(
            wire.as_slice(),
            ProtocolSessionLimits::new(16 * 1024 * 1024, Duration::from_secs(1)),
        );
        assert_eq!(
            reader
                .read_operation()
                .expect("BuildDerivation operation reads"),
            nix_worker_protocol::WorkerOperation::BuildDerivation
        );
        let error = reader
            .complete_build_derivation()
            .expect_err("non-normal build mode must fail before admission");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}

fn decode_build_derivation_request(
    system: &str,
    mode: u64,
) -> nix_worker_protocol::BuildDerivationRequest {
    decode_request(system, output_path(), mode)
}

fn backends(system: &str, features: &[&str]) -> Vec<BackendTarget> {
    vec![
        BackendTarget::new("fixture", BackendKind::Local, system, features)
            .expect("backend parses"),
    ]
}

fn decode_request_with_system_and_features(
    system: &str,
    features: &str,
) -> nix_worker_protocol::BuildDerivationRequest {
    let wire = build_request_wire_with_environment(
        system,
        output_path(),
        0,
        "printf telchar-remote-build > $out",
        Some(features),
    );
    decode_wire(wire)
}

fn decode_request(
    system: &str,
    environment_output: &[u8],
    mode: u64,
) -> nix_worker_protocol::BuildDerivationRequest {
    let wire = build_request_wire(system, environment_output, mode);
    let mut reader = WorkerReader::new(
        wire.as_slice(),
        ProtocolSessionLimits::new(16 * 1024 * 1024, Duration::from_secs(1)),
    );
    let operation = reader.read_operation().expect("operation reads");
    assert_eq!(
        operation,
        nix_worker_protocol::WorkerOperation::BuildDerivation
    );
    reader
        .complete_build_derivation()
        .expect("worker request decodes for admission test")
}

fn decode_request_with_hash(
    hash_algorithm: &[u8],
    hash: &[u8],
) -> nix_worker_protocol::BuildDerivationRequest {
    decode_wire(build_request_wire_with_output_authority(
        "x86_64-linux",
        output_path(),
        0,
        "printf telchar-remote-build > $out",
        None,
        hash_algorithm,
        hash,
    ))
}

fn decode_request_with_features(features: &str) -> nix_worker_protocol::BuildDerivationRequest {
    let wire = build_request_wire_with_environment(
        "x86_64-linux",
        output_path(),
        0,
        "printf telchar-remote-build > $out",
        Some(features),
    );
    decode_wire(wire)
}

fn decode_request_with_command(command: &str) -> nix_worker_protocol::BuildDerivationRequest {
    let wire = build_request_wire_with_command("x86_64-linux", output_path(), 0, command);
    decode_wire(wire)
}

fn decode_wire(wire: Vec<u8>) -> nix_worker_protocol::BuildDerivationRequest {
    let mut reader = WorkerReader::new(
        wire.as_slice(),
        ProtocolSessionLimits::new(16 * 1024 * 1024, Duration::from_secs(1)),
    );
    assert_eq!(
        reader.read_operation().expect("operation reads"),
        nix_worker_protocol::WorkerOperation::BuildDerivation
    );
    reader
        .complete_build_derivation()
        .expect("worker request decodes")
}

fn build_request_wire_without_outputs() -> Vec<u8> {
    let mut wire = Vec::new();
    write_worker_integer(&mut wire, 36);
    write_worker_byte_string(&mut wire, drv_path());
    write_worker_integer(&mut wire, 0);
    write_worker_integer(&mut wire, 0);
    write_worker_byte_string(&mut wire, b"x86_64-linux");
    write_worker_byte_string(&mut wire, b"/bin/sh");
    write_worker_integer(&mut wire, 2);
    write_worker_byte_string(&mut wire, b"-c");
    write_worker_byte_string(&mut wire, b"printf telchar-remote-build");
    write_worker_integer(&mut wire, 3);
    for (key, value) in [
        (b"builder".as_slice(), b"/bin/sh".as_slice()),
        (
            b"name".as_slice(),
            b"telchar-build-derivation-contract".as_slice(),
        ),
        (b"system".as_slice(), b"x86_64-linux".as_slice()),
    ] {
        write_worker_byte_string(&mut wire, key);
        write_worker_byte_string(&mut wire, value);
    }
    write_worker_integer(&mut wire, 0);
    wire
}

fn build_request_wire(system: &str, environment_output: &[u8], mode: u64) -> Vec<u8> {
    build_request_wire_with_command(
        system,
        environment_output,
        mode,
        "printf telchar-remote-build > $out",
    )
}

fn build_request_wire_with_command(
    system: &str,
    environment_output: &[u8],
    mode: u64,
    command: &str,
) -> Vec<u8> {
    build_request_wire_with_environment(system, environment_output, mode, command, None)
}

fn build_request_wire_with_environment(
    system: &str,
    environment_output: &[u8],
    mode: u64,
    command: &str,
    required_system_features: Option<&str>,
) -> Vec<u8> {
    build_request_wire_with_output_authority(
        system,
        environment_output,
        mode,
        command,
        required_system_features,
        b"",
        b"",
    )
}

fn build_structured_fixed_output_request() -> Vec<u8> {
    let mut wire = Vec::new();
    write_worker_integer(&mut wire, 36);
    write_worker_byte_string(&mut wire, drv_path());
    write_worker_integer(&mut wire, 1);
    write_worker_byte_string(&mut wire, b"out");
    write_worker_byte_string(&mut wire, output_path());
    write_worker_byte_string(&mut wire, b"sha256");
    write_worker_byte_string(
        &mut wire,
        b"0000000000000000000000000000000000000000000000000000000000000000",
    );
    write_worker_integer(&mut wire, 0);
    write_worker_byte_string(&mut wire, b"x86_64-linux");
    write_worker_byte_string(&mut wire, b"/bin/sh");
    write_worker_integer(&mut wire, 2);
    write_worker_byte_string(&mut wire, b"-c");
    write_worker_byte_string(&mut wire, b"printf fixed > $out");
    write_worker_integer(&mut wire, 1);
    write_worker_byte_string(&mut wire, b"out");
    write_worker_byte_string(&mut wire, output_path());
    write_worker_integer(&mut wire, 0);
    wire
}

fn build_request_wire_with_output_authority(
    system: &str,
    environment_output: &[u8],
    mode: u64,
    command: &str,
    required_system_features: Option<&str>,
    hash_algorithm: &[u8],
    hash: &[u8],
) -> Vec<u8> {
    let mut wire = Vec::new();
    write_worker_integer(&mut wire, 36);
    write_worker_byte_string(&mut wire, drv_path());
    write_worker_integer(&mut wire, 1);
    write_worker_byte_string(&mut wire, b"out");
    write_worker_byte_string(&mut wire, output_path());
    write_worker_byte_string(&mut wire, hash_algorithm);
    write_worker_byte_string(&mut wire, hash);
    write_worker_integer(&mut wire, 0);
    write_worker_byte_string(&mut wire, system.as_bytes());
    write_worker_byte_string(&mut wire, b"/bin/sh");
    write_worker_integer(&mut wire, 2);
    write_worker_byte_string(&mut wire, b"-c");
    write_worker_byte_string(&mut wire, command.as_bytes());
    write_worker_integer(&mut wire, 4 + u64::from(required_system_features.is_some()));
    for (key, value) in [
        (b"builder".as_slice(), b"/bin/sh".as_slice()),
        (
            b"name".as_slice(),
            b"telchar-build-derivation-contract".as_slice(),
        ),
        (b"out".as_slice(), environment_output),
        (b"system".as_slice(), system.as_bytes()),
    ] {
        write_worker_byte_string(&mut wire, key);
        write_worker_byte_string(&mut wire, value);
    }
    if let Some(features) = required_system_features {
        write_worker_byte_string(&mut wire, b"requiredSystemFeatures");
        write_worker_byte_string(&mut wire, features.as_bytes());
    }
    write_worker_integer(&mut wire, mode);
    wire
}

fn drv_path() -> &'static [u8] {
    b"/nix/store/00000000000000000000000000000000-telchar-build-derivation-contract.drv"
}

fn regular_nar(contents: &[u8]) -> Vec<u8> {
    let mut nar = Vec::new();
    for value in [
        b"nix-archive-1".as_slice(),
        b"(".as_slice(),
        b"type".as_slice(),
        b"regular".as_slice(),
        b"contents".as_slice(),
        contents,
        b")".as_slice(),
    ] {
        write_worker_byte_string(&mut nar, value);
    }
    nar
}

fn output_path() -> &'static [u8] {
    b"/nix/store/11111111111111111111111111111111-telchar-build-derivation-contract"
}
