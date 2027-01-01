use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct AdminConnection {
    pub socket_directory: PathBuf,
    pub port: u16,
}

impl AdminConnection {
    pub fn config(&self, database: &str) -> tokio_postgres::Config {
        let mut config = tokio_postgres::Config::new();
        config
            .host_path(&self.socket_directory)
            .port(self.port)
            .user("cloud_admin")
            .dbname(database);
        config
    }
}
