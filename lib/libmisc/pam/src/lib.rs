mod device_code_auth;
mod login_flow_machine;
mod pkce;
mod server;
mod xai_device_code_auth;

const MIME_FORM_URLENCODED: &str = "application/x-www-form-urlencoded";

fn form_body(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .finish()
}

pub use chaos_client::BuildCustomCaTransportError as BuildLoginHttpClientError;
pub use device_code_auth::DeviceCode;
pub use device_code_auth::complete_device_code_login;
pub use device_code_auth::request_device_code;
pub use device_code_auth::run_device_code_login;
pub use login_flow_machine::LoginFlowCancel;
pub use login_flow_machine::LoginFlowHandle;
pub use login_flow_machine::LoginFlowMode;
pub use login_flow_machine::LoginFlowUpdate;
pub use login_flow_machine::spawn_login_flow;
pub use server::LoginServer;
pub use server::ServerOptions;
pub use server::ShutdownHandle;
pub use server::run_login_server;
pub use xai_device_code_auth::XAI_OAUTH_CLIENT_ID;
pub use xai_device_code_auth::XAI_OAUTH_ISSUER;
pub use xai_device_code_auth::XaiDeviceCode;
pub use xai_device_code_auth::XaiDeviceCodeOptions;
pub use xai_device_code_auth::complete_xai_device_code_login;
pub use xai_device_code_auth::request_xai_device_code;
