fn main() -> Result<(), dbt_adbc::install::InstallError> {
    dbt_adbc::pre_install_all_drivers(None)
}
