use crate::error::AppError;
use crate::models::EffectiveAccessContext;
use crate::oauth::validator::VerifiedToken;

/// Authenticated caller context injected into gRPC request extensions by `OAuthService`.
#[derive(Debug, Clone)]
pub struct AuthContext {
    pub token: VerifiedToken,
    pub access: EffectiveAccessContext,
}

/// Coarse capability requirement enforced before dispatching each gRPC method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcPermission {
    /// Any valid authenticated user (`can_access_library`).
    Authenticated,
    /// Dashboard creation, updates, deletion, and personal namespace changes (`can_edit_dashboards`).
    EditDashboards,
    /// Group / space management (`can_manage_groups`).
    ManageGroups,
    /// Workflow creation, updates, deletion, and cloning (`can_manage_workflows`).
    ManageWorkflows,
    /// Connection profile reads and mutations (`can_manage_connections`).
    ManageConnections,
    /// Protobuf registry uploads, updates, and deletions (`can_manage_protos`).
    ManageProtos,
    /// Trusted CA certificate uploads, updates, and deletions (`can_manage_cas`).
    ManageCas,
    /// Database administration and SurrealQL execution (`can_manage_database`).
    ManageDatabase,
    /// Platform-wide administration (`is_admin`).
    AdminOnly,
}

/// Maps every gRPC URI path in `solid.v1` to its required `RpcPermission`.
///
/// Unrecognized paths fail closed by requiring `RpcPermission::AdminOnly`.
pub fn required_permission_for_path(path: &str) -> RpcPermission {
    match path {
        // UserProvisioningService — Platform Administration
        "/solid.v1.UserProvisioningService/InitSchema"
        | "/solid.v1.UserProvisioningService/ProvisionUser"
        | "/solid.v1.UserProvisioningService/ListUsers"
        | "/solid.v1.UserProvisioningService/UpdateUser"
        | "/solid.v1.UserProvisioningService/AssignPlatformRole"
        | "/solid.v1.UserProvisioningService/DeleteUser" => RpcPermission::AdminOnly,

        // UserProvisioningService — SurrealDB Users
        "/solid.v1.UserProvisioningService/ProvisionDbUser"
        | "/solid.v1.UserProvisioningService/ListDbUsers"
        | "/solid.v1.UserProvisioningService/RemoveDbUser" => RpcPermission::ManageDatabase,

        // UserProvisioningService — User Inspection & Group Reads
        "/solid.v1.UserProvisioningService/GetUser"
        | "/solid.v1.UserProvisioningService/GetEffectiveAccess"
        | "/solid.v1.UserProvisioningService/ListUserGroups"
        | "/solid.v1.UserProvisioningService/GetGroup"
        | "/solid.v1.UserProvisioningService/ListGroups"
        | "/solid.v1.UserProvisioningService/ListGroupMembers" => RpcPermission::Authenticated,

        // UserProvisioningService — Group Mutations
        "/solid.v1.UserProvisioningService/CreateGroup"
        | "/solid.v1.UserProvisioningService/DeleteGroup"
        | "/solid.v1.UserProvisioningService/AssignGroupMember"
        | "/solid.v1.UserProvisioningService/RemoveGroupMember" => RpcPermission::ManageGroups,

        // DashboardService
        "/solid.v1.DashboardService/GetDashboard" | "/solid.v1.DashboardService/ListDashboards" => {
            RpcPermission::Authenticated
        }
        "/solid.v1.DashboardService/CreateDashboard"
        | "/solid.v1.DashboardService/UpdateDashboard"
        | "/solid.v1.DashboardService/DeleteDashboard"
        | "/solid.v1.DashboardService/SaveUserNamespace" => RpcPermission::EditDashboards,

        // WorkflowService
        "/solid.v1.WorkflowService/GetWorkflow" | "/solid.v1.WorkflowService/ListWorkflows" => {
            RpcPermission::Authenticated
        }
        "/solid.v1.WorkflowService/CreateWorkflow"
        | "/solid.v1.WorkflowService/UpdateWorkflow"
        | "/solid.v1.WorkflowService/DeleteWorkflow"
        | "/solid.v1.WorkflowService/CloneWorkflow" => RpcPermission::ManageWorkflows,

        // ConnectionService (reads & writes restricted because config_json may hold secrets)
        "/solid.v1.ConnectionService/CreateConnection"
        | "/solid.v1.ConnectionService/GetConnection"
        | "/solid.v1.ConnectionService/ListConnections"
        | "/solid.v1.ConnectionService/UpdateConnection"
        | "/solid.v1.ConnectionService/DeleteConnection" => RpcPermission::ManageConnections,

        // RegistryService
        "/solid.v1.RegistryService/GetProto"
        | "/solid.v1.RegistryService/ListProtos"
        | "/solid.v1.RegistryService/GetCaCert"
        | "/solid.v1.RegistryService/ListCaCerts" => RpcPermission::Authenticated,
        "/solid.v1.RegistryService/UploadProto"
        | "/solid.v1.RegistryService/UpdateProto"
        | "/solid.v1.RegistryService/DeleteProto" => RpcPermission::ManageProtos,
        "/solid.v1.RegistryService/UploadCaCert"
        | "/solid.v1.RegistryService/UpdateCaCert"
        | "/solid.v1.RegistryService/DeleteCaCert" => RpcPermission::ManageCas,

        // DatabaseService
        "/solid.v1.DatabaseService/ListDatabases"
        | "/solid.v1.DatabaseService/CreateDatabase"
        | "/solid.v1.DatabaseService/UpdateDatabaseMeta"
        | "/solid.v1.DatabaseService/ExecuteQuery" => RpcPermission::ManageDatabase,

        // Fail closed for any unknown / newly added RPC method
        _ => RpcPermission::AdminOnly,
    }
}

impl AuthContext {
    /// Returns true if the caller's effective platform role is `admin`.
    pub fn is_admin(&self) -> bool {
        self.access.is_admin
    }

    /// Checks whether the caller satisfies the required `RpcPermission`.
    pub fn check_permission(&self, perm: RpcPermission) -> Result<(), AppError> {
        let caps = &self.access.capabilities;
        let allowed = match perm {
            RpcPermission::Authenticated => caps.can_access_library,
            RpcPermission::EditDashboards => caps.can_edit_dashboards,
            RpcPermission::ManageGroups => caps.can_manage_groups,
            RpcPermission::ManageWorkflows => caps.can_manage_workflows,
            RpcPermission::ManageConnections => caps.can_manage_connections,
            RpcPermission::ManageProtos => caps.can_manage_protos,
            RpcPermission::ManageCas => caps.can_manage_cas,
            RpcPermission::ManageDatabase => caps.can_manage_database,
            RpcPermission::AdminOnly => self.access.is_admin,
        };

        if allowed {
            Ok(())
        } else {
            Err(AppError::Unauthorized(format!(
                "Role '{}' lacks required permission ({perm:?})",
                self.access.platform_role
            )))
        }
    }

    /// Returns true if the caller is an admin or `sub_or_username` refers to the caller.
    pub fn is_admin_or_self(&self, sub_or_username: &str) -> bool {
        if self.is_admin() {
            return true;
        }

        let trimmed = sub_or_username
            .trim()
            .trim_matches(|c| c == '⟨' || c == '⟩' || c == '`');
        let key = trimmed
            .strip_prefix("user_profile:")
            .unwrap_or(trimmed)
            .trim_matches(|c| c == '⟨' || c == '⟩' || c == '`');

        if key.is_empty() {
            return false;
        }

        if key == self.access.sub || key.eq_ignore_ascii_case(&self.access.username) {
            return true;
        }

        self.access
            .email
            .as_deref()
            .is_some_and(|email| key.eq_ignore_ascii_case(email))
    }

    /// Returns true if the caller is an admin, the group owner, or has `manager` rights
    /// on the group or any dot-separated ancestor group.
    pub fn can_manage_group(&self, group_name: &str, group_owner: &str) -> bool {
        if self.is_admin() {
            return true;
        }

        let clean_owner = group_owner.trim();
        if !clean_owner.is_empty()
            && (clean_owner == self.access.sub
                || clean_owner.eq_ignore_ascii_case(&self.access.username))
        {
            return true;
        }

        let clean_group = group_name.trim().to_lowercase();
        if clean_group.is_empty() {
            return false;
        }

        // Check exact group and each dot-separated parent namespace (e.g. `engineering.backend` -> `engineering`).
        let mut candidate = clean_group.as_str();
        loop {
            let expected_grant = format!("{candidate}:manager");
            if self
                .access
                .group_grants
                .iter()
                .any(|g| g == &expected_grant)
            {
                return true;
            }
            match candidate.rsplit_once('.') {
                Some((parent, _)) => candidate = parent,
                None => break,
            }
        }

        false
    }
}
