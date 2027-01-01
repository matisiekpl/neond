#[path = "e2e/common.rs"]
mod common;

#[path = "e2e/branch_delete.rs"]
mod branch_delete;
#[path = "e2e/branch_export.rs"]
mod branch_export;
#[path = "e2e/branch_recovery.rs"]
mod branch_recovery;
#[path = "e2e/mgmt_api.rs"]
mod mgmt_api;
#[path = "e2e/postgis.rs"]
mod postgis;
#[path = "e2e/superuser_access.rs"]
mod superuser_access;
#[path = "e2e/wal_retention.rs"]
mod wal_retention;
