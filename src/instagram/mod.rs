pub mod accounts;
mod bloks;
pub mod credentials;
pub mod device;
mod health;
mod login;
mod pool;
mod response;
pub mod session;
pub mod store;
pub use pool::{Lease, Pool, Status};
mod client;
mod import;
pub use import::ImportResult;
#[cfg(test)]
mod tests;

#[cfg(test)]
impl login::Endpoints {
    fn fixture(origin: &str) -> Self {
        Self {
            api: origin.to_owned(),
            bootstrap: origin.to_owned(),
            probe: format!("{origin}/probe"),
        }
    }
}

#[cfg(test)]
impl Pool {
    pub(crate) async fn at(
        cfg: std::sync::Arc<crate::Config>,
        origin: &str,
    ) -> crate::Result<std::sync::Arc<Self>> {
        Self::connect(cfg, vec![String::new()], login::Endpoints::fixture(origin)).await
    }
}
