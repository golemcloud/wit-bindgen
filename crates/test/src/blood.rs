use crate::config::WitConfig;
use crate::{Compile, LanguageMethods, Runner, Verify};
use anyhow::{Context, Result, bail};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Blood;

/// Features that Blood's wasm uses and `wasm-opt` has to accept.
const FEATURES: &[&str] = &[
    "--enable-simd",
    "--enable-bulk-memory",
    "--enable-bulk-memory-opt",
    "--enable-sign-ext",
    "--enable-nontrapping-float-to-int",
    "--enable-mutable-globals",
    "--enable-multivalue",
    "--enable-reference-types",
];

/// Binaryen's optimizer. `WASM_OPT` overrides the one on `PATH`.
fn wasm_opt() -> Command {
    Command::new(env::var_os("WASM_OPT").unwrap_or_else(|| "wasm-opt".into()))
}

fn build(runner: &Runner, dir: &Path, output: &Path) -> Result<()> {
    runner.run_command(
        Command::new("blood")
            .current_dir(dir)
            .args(["build", "component", "--emit", "cdylib"])
            .args(["--target", "wasm32-unknown-unknown", "-o"])
            .arg(output),
    )
}

/// Finds the file below `dir` that has the line `namespace`.
fn find_source(dir: &Path, namespace: &str) -> Result<Option<PathBuf>> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            if let Some(found) = find_source(&path, namespace)? {
                return Ok(Some(found));
            }
        } else if fs::read_to_string(&path)?
            .lines()
            .any(|line| line == namespace)
        {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

impl LanguageMethods for Blood {
    fn display(&self) -> &str {
        "blood"
    }

    fn comment_prefix_for_test_config(&self) -> Option<&str> {
        Some("//@")
    }

    fn default_bindgen_args(&self) -> &[&str] {
        &["--generate-stubs"]
    }

    fn codegen_test_variants(&self) -> &[(&str, &[&str])] {
        &[("async", &["--async=all"])]
    }

    fn should_fail_verify(
        &self,
        _runner: &Runner,
        name: &str,
        config: &WitConfig,
        _args: &[String],
    ) -> bool {
        // Exported resources are not implemented yet.
        const EXPORTED_RESOURCES: &[&str] = &[
            "async-many-arguments.wit",
            "async-trait-function.wit",
            "import-and-export-resource-alias.wit",
            "import-and-export-resource.wit",
            "issue1466.wit",
            "issue929-no-import.wit",
            "issue929-only-methods.wit",
            "issue929.wit",
            "outlined-lowering.wit",
            "outlined-resources.wit",
            "resource-alias.wit",
            "resource-borrow-in-record-export.wit",
            "resource-fallible-constructor.wit",
            "resource-local-alias-borrow.wit",
            "resource-local-alias.wit",
            "resources-in-aggregates.wit",
            "resources-with-futures.wit",
            "resources-with-lists.wit",
            "resources-with-streams.wit",
            "resources.wit",
        ];
        let name = name.strip_suffix("-async").unwrap_or(name);
        config.error_context
            || EXPORTED_RESOURCES.contains(&name)
            || name == "named-fixed-length-list.wit"
            // Blood cannot hash its character type.
            || name == "map.wit"
    }

    fn prepare(&self, runner: &mut Runner) -> Result<()> {
        println!("Testing if the Blood toolchain and `wasm-opt` exist...");
        if runner
            .run_command(Command::new("blood").arg("--version"))
            .is_err()
        {
            bail!("Blood toolchain not found. Check out <https://blood-lang.org>");
        }
        runner
            .run_command(wasm_opt().arg("--version"))
            .context("`wasm-opt` not found, install Binaryen or set `WASM_OPT`")
    }

    fn compile(&self, runner: &Runner, compile: &Compile<'_>) -> Result<()> {
        // A test replaces the stub file of the namespace it declares.
        let source = &compile.component.contents;
        let namespace = source
            .lines()
            .find(|line| line.starts_with("namespace "))
            .context("a Blood test has to declare its namespace")?;
        let path = find_source(&compile.bindings_dir.join("src"), namespace)?
            .with_context(|| format!("no stub was generated for `{namespace}`"))?;
        fs::write(&path, source).with_context(|| format!("failed to write {path:?}"))?;

        let core = env::current_dir()?.join(compile.output.with_extension("core.wasm"));
        build(runner, compile.bindings_dir, &core)?;
        // The runtime suspends Blood code with Asyncify.
        let output = compile.output.with_extension("async.wasm");
        runner.run_command(
            wasm_opt()
                .args(FEATURES)
                .args(["--asyncify", "--pass-arg=asyncify-imports@none.none"])
                .arg("-O2")
                .arg(&core)
                .arg("-o")
                .arg(&output),
        )?;
        runner.convert_p1_to_component(&output, compile)
    }

    fn verify(&self, runner: &Runner, verify: &Verify<'_>) -> Result<()> {
        runner.run_command(
            Command::new("blood")
                .current_dir(verify.bindings_dir)
                .args(["--all-errors", "check"]),
        )?;
        // A library needs an export, which import-only worlds do not have.
        if !verify.bindings_dir.join("src/golem/entry.blood").exists() {
            return Ok(());
        }
        let output = env::current_dir()?
            .join(verify.artifacts_dir)
            .join("tmp.wasm");
        build(runner, verify.bindings_dir, &output)
    }
}
