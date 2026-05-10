use assert_fs::prelude::*;
use predicates::prelude::predicate;
use uv_static::EnvVars;
use uv_test::uv_snapshot;

#[test]
fn pepip_install_links_from_shared_store() -> anyhow::Result<()> {
    let context = uv_test::test_context!("3.12").with_filtered_counts();
    let pepip_home = context.temp_dir.child("pepip-home");

    uv_snapshot!(context.filters(), context.pepip()
        .arg("install")
        .arg("iniconfig==2.0.0")
        .env("PEPIP_HOME", pepip_home.path()), @"
    success: true
    exit_code: 0
    ----- stdout -----
    Successfully installed and linked 2 entries into '.venv'.

    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Creating virtual environment at: pepip-home/global-venv
    Activate with: source pepip-home/global-venv/[BIN]/activate
    Using CPython 3.12.[X] interpreter at: .venv/bin/python
    Resolved [N] packages in [TIME]
    Prepared [N] packages in [TIME]
    Installed [N] packages in [TIME]
     + iniconfig==2.0.0
    "
    );

    pepip_home.child("packages").assert(predicate::path::is_dir());
    let package = context.site_packages().join("iniconfig");
    let metadata = fs_err::symlink_metadata(package)?;
    assert!(metadata.file_type().is_symlink());

    Ok(())
}

#[test]
fn pepip_forwards_non_install_invocations_to_uv() {
    let context = uv_test::test_context_with_versions!(&[]);

    uv_snapshot!(context.filters(), context.pepip().arg("--version"), @"
    success: true
    exit_code: 0
    ----- stdout -----
    uv [VERSION] ([COMMIT] DATE)

    ----- stderr -----
    "
    );
}

#[test]
fn pepip_install_requires_a_source() {
    let context = uv_test::test_context_with_versions!(&[]);

    uv_snapshot!(context.filters(), context.pepip().arg("install").env(EnvVars::UV_NO_WRAP, "1"), @"
    success: false
    exit_code: 2
    ----- stdout -----

    ----- stderr -----
    error: the following required arguments were not provided:
      <PACKAGE|--requirements <REQUIREMENTS>>

    Usage: uv pepip install <PACKAGE|--requirements <REQUIREMENTS>>

    For more information, try '--help'.
    "
    );
}
