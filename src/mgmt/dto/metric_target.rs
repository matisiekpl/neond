use uuid::Uuid;

use crate::mgmt::compute::admin::AdminConnection;

#[derive(Clone, Debug)]
pub struct MetricTarget {
    pub branch_id: Uuid,
    pub pid: u32,
    pub admin_connection: AdminConnection,
    pub metrics_port: u16,
}
