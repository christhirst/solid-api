pub mod pb {
    tonic::include_proto!("solid.v1");
}

pub mod service;
pub use service::{GrpcSolidService, GrpcUserProvisioningService};

use crate::grpc::pb::connection_service_server::ConnectionServiceServer;
use crate::grpc::pb::dashboard_service_server::DashboardServiceServer;
use crate::grpc::pb::database_service_server::DatabaseServiceServer;
use crate::grpc::pb::registry_service_server::RegistryServiceServer;
use crate::grpc::pb::user_provisioning_service_server::UserProvisioningServiceServer;
use crate::grpc::pb::workflow_service_server::WorkflowServiceServer;
use crate::oauth::OAuthLayer;
use crate::store::Store;

/// Builds the Tonic gRPC [`Router`] registering all 6 SolidFlow services behind `oauth_layer`.
pub fn build_grpc_router(
    store: Store,
    oauth_layer: OAuthLayer,
) -> tonic::transport::server::Router<
    tower::layer::util::Stack<OAuthLayer, tower::layer::util::Identity>,
> {
    let svc = GrpcSolidService::new(store);
    tonic::transport::Server::builder()
        .layer(oauth_layer)
        .add_service(UserProvisioningServiceServer::new(svc.clone()))
        .add_service(DashboardServiceServer::new(svc.clone()))
        .add_service(WorkflowServiceServer::new(svc.clone()))
        .add_service(ConnectionServiceServer::new(svc.clone()))
        .add_service(RegistryServiceServer::new(svc.clone()))
        .add_service(DatabaseServiceServer::new(svc))
}
