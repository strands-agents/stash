#![forbid(unsafe_code)]

//! Any MCP server as a [`Source`]: the tools that it lists, each a file in the
//! source's `_tools/` folder. The server is remote, at a `url`, or local: a
//! `command` that Stash runs and reaches over its stdin and stdout.

use std::collections::BTreeMap;
use std::sync::Arc;

use stash_backend::{
    BackendError, CapabilitySet, Endpoint, EndpointAuth, EnvValue, Headers, Invocation,
    InvokeResult, Invokes, McpClient, NonBlank, Result, SharedClients, Source, ToolDescriptor,
    project,
};

stash_backend::source_config! {
    /// The keys of an MCP server source.
    // What `server` checks, for an editor: `url` or `command`; with
    // `command`, no `url`, no `region`, and no `auth` but `none`; with `url`,
    // no `env`.
    #[schemars(extend(
        "if" = { "not": { "required": ["url"] } },
        "then" = { "required": ["command"] },
        "dependentSchemas" = {
            "command": { "properties": { "url": false, "region": false, "auth": { "required": ["none"] } } },
            "url": { "properties": { "env": false } }
        }
    ))]
    pub struct McpConfig {
        /// The server's MCP endpoint, for example `https://example.com/mcp`. It
        /// must be `https`, or `http` on the loopback. Set `url` or
        /// `command`, not both.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Server URL")]
        pub url: Option<String>,
        /// The program that runs a local server, for example `uvx` or `npx`.
        /// Stash starts it with `args` and talks to it over its stdin and
        /// stdout. Of the daemon's environment, the program gets only `PATH`,
        /// `HOME`, the user, shell, terminal, language, and temp-folder
        /// variables, and the proxy variables. Give it anything else in `env`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Server command")]
        pub command: Option<NonBlank>,
        /// The arguments of `command`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(title = "Server arguments")]
        pub args: Vec<String>,
        /// The environment variables of `command`. A value is text,
        /// `{ from_env = "NAME" }` for a variable of the daemon's environment,
        /// `{ file = "/path" }` for a secret in a file, or
        /// `{ command = ["program", "arg"] }` for what a program prints. Each
        /// value is read when the server starts.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        #[schemars(title = "Server environment", extend("x-advanced" = true))]
        pub env: BTreeMap<String, EnvValue>,
        /// How each request to a `url` is authorized: `none` (the default),
        /// `bearer`, or `sigv4` for a server on AgentCore.
        #[serde(default, skip_serializing_if = "stash_backend::is_default_auth")]
        #[schemars(title = "Auth", extend("default" = { "none": {} }))]
        pub auth: EndpointAuth,
        /// The region that SigV4 signs for. With no region, it comes from the
        /// URL's host. Only `sigv4` uses it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Region", extend("x-advanced" = true))]
        pub region: Option<NonBlank>,
        /// More headers for each request to a `url`, by name, each from `env`
        /// or `file`, for example `{ "X-ID-Token" = { file = "/run/id-token" } }`.
        #[serde(default, skip_serializing_if = "Headers::is_empty")]
        #[schemars(title = "Headers", extend("x-advanced" = true))]
        pub headers: Headers,
        /// The Model Context Protocol (MCP) version to ask for. With none, the
        /// client asks for its default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(title = "Protocol version", extend("x-advanced" = true))]
        pub protocol_version: Option<NonBlank>,
    }
}

/// Where a source's server is.
pub enum Server<'a> {
    Remote(Endpoint),
    Local {
        program: &'a str,
        args: &'a [String],
        env: &'a BTreeMap<String, EnvValue>,
    },
}

impl McpConfig {
    /// The server, checked: exactly one of `url` and `command`; for a `url`,
    /// the URL parses and SigV4 has a region; `auth` and `region` only with a
    /// `url`; `env` only with a `command`, and each of its names one that a
    /// process can have.
    pub fn server(&self) -> std::result::Result<Server<'_>, String> {
        match (&self.url, &self.command) {
            (Some(_), None) if !self.env.is_empty() => {
                Err("`env` applies only to a `command`".into())
            }
            (Some(url), None) => Endpoint::new(url, self.region.as_deref(), self.auth.clone())
                .map(|endpoint| Server::Remote(endpoint.with_headers(self.headers.clone()))),
            (None, Some(program))
                if stash_backend::is_default_auth(&self.auth)
                    && self.region.is_none()
                    && self.headers.is_empty() =>
            {
                if let Some(name) = self
                    .env
                    .keys()
                    .find(|name| name.is_empty() || name.contains(['=', '\0']))
                {
                    return Err(format!(
                        "{name:?} in `env` is not a variable name: it must not be empty or hold = or NUL"
                    ));
                }
                Ok(Server::Local {
                    program,
                    args: &self.args,
                    env: &self.env,
                })
            }
            (None, Some(_)) => Err("`auth`, `region`, and `headers` apply only to a `url`".into()),
            (Some(_), Some(_)) => Err("set `url` or `command`, not both".into()),
            (None, None) => {
                Err("set `url` for a remote server or `command` for a local one".into())
            }
        }
    }
}

/// An MCP server, and the tools that it listed when the source started.
pub struct Mcp {
    client: Arc<McpClient>,
    tools: Vec<ToolDescriptor>,
}

impl Source for Mcp {
    type Config = McpConfig;
    const CAPABILITIES: CapabilitySet<Self> = CapabilitySet::new().invoke();

    fn validate_config(config: &McpConfig) -> std::result::Result<(), String> {
        config.server().map(|_| ())
    }

    async fn init(config: McpConfig, clients: &SharedClients) -> Result<Self> {
        let version = config.protocol_version.as_deref();
        let client = match config
            .server()
            .map_err(|error| BackendError::validation().with_code(error))?
        {
            Server::Remote(endpoint) => clients.mcp(&endpoint, version).await?,
            Server::Local { program, args, env } => clients.mcp_stdio(program, args, env, version),
        };
        let tools = client.discover_tools().await?;
        Ok(Mcp { client, tools })
    }

    async fn stop(&self) {
        self.client.stop().await;
    }

    fn instructions(&self) -> Option<String> {
        self.client.instructions()
    }
}

impl Invokes for Mcp {
    fn tools(&self) -> Vec<ToolDescriptor> {
        self.tools.clone()
    }

    async fn invoke(&self, call: &Invocation<'_>) -> Result<InvokeResult> {
        let answer = (self.client)
            .tools_call_once(call.tool, call.tool, call.input.clone())
            .await;
        Ok(project(call, &answer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use stash_backend::BackendErrorKind;
    use stash_backend::stub::{StubEndpoint, StubResponse};

    fn config(text: &str) -> std::result::Result<McpConfig, toml::de::Error> {
        toml::from_str(text)
    }

    fn remote(config: &McpConfig) -> Endpoint {
        match config.server() {
            Ok(Server::Remote(endpoint)) => endpoint,
            _ => panic!("not a remote server"),
        }
    }

    fn tools_list(tools: serde_json::Value) -> StubResponse {
        StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": { "tools": tools } }))
    }

    #[test]
    fn a_server_needs_only_a_url_and_signs_nothing_by_default() {
        let plain = config("url = \"https://mcp.example.com/mcp\"\n").unwrap();
        assert_eq!(plain.auth, EndpointAuth::Anonymous {});
        let endpoint = remote(&plain);
        assert_eq!(endpoint.region(), None);
        assert_eq!(
            toml::to_string(&plain).unwrap(),
            "url = \"https://mcp.example.com/mcp\"\n",
            "the default auth is not written"
        );

        let full = config(
            "url = \"https://gw.gateway.bedrock-agentcore.us-west-2.amazonaws.com/mcp\"\n\
             auth = { sigv4 = {} }\nprotocol_version = \"2025-06-18\"\n",
        )
        .unwrap();
        assert_eq!(remote(&full).region(), Some("us-west-2"));
        assert_eq!(full.protocol_version.as_deref(), Some("2025-06-18"));
        let written = toml::to_string(&full).unwrap();
        assert_eq!(config(&written).unwrap(), full);
    }

    #[test]
    fn a_config_with_an_unknown_key_is_refused() {
        let unknown = config("url = \"https://mcp.example.com/mcp\"\ntarget = \"t\"\n");
        assert!(
            unknown
                .unwrap_err()
                .to_string()
                .contains("unknown field `target`")
        );
    }

    #[test]
    fn a_local_server_is_a_command_with_its_arguments() {
        let local =
            config("command = \"uvx\"\nargs = [\"mcp-server-git\", \"--repository\", \"/repo\"]\n")
                .unwrap();

        let Ok(Server::Local { program, args, .. }) = local.server() else {
            panic!("not a local server");
        };
        assert_eq!(program, "uvx");
        assert_eq!(args, ["mcp-server-git", "--repository", "/repo"]);
        let written = toml::to_string(&local).unwrap();
        assert_eq!(config(&written).unwrap(), local);
        let bare = config("command = \"mcp-server-memory\"\n").unwrap();
        assert!(bare.args.is_empty());
    }

    #[test]
    fn a_local_server_takes_an_env_of_text_variables_and_files_and_writes_it_back() {
        let local = config(
            "command = \"uvx\"\n[env]\nLOG_LEVEL = \"info\"\nREGION = { from_env = \"AWS_REGION\" }\nTOKEN = { file = \"/run/gh-token\" }\n",
        )
        .unwrap();

        let Ok(Server::Local { env, .. }) = local.server() else {
            panic!("not a local server");
        };
        let names: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(names, ["LOG_LEVEL", "REGION", "TOKEN"]);
        assert_eq!(env["LOG_LEVEL"], EnvValue::Text("info".to_string()));
        let written = toml::to_string(&local).unwrap();
        assert_eq!(config(&written).unwrap(), local);
        assert!(config("command = \"uvx\"\nenv = { T = { file = \"token\" } }\n").is_err());
        assert!(config("command = \"uvx\"\nenv = { T = { from_env = \" \" } }\n").is_err());
        assert!(config("command = \"uvx\"\nenv = { T = { env = \"X\" } }\n").is_err());
    }

    #[test]
    fn env_is_refused_on_a_url_and_a_name_with_an_equals_sign_is_refused() {
        let refused = |text: &str| Mcp::validate_config(&config(text).unwrap()).unwrap_err();

        assert!(
            refused("url = \"https://mcp.example.com/mcp\"\nenv = { T = \"x\" }\n")
                .contains("`env` applies only to a `command`")
        );
        assert!(
            refused("command = \"uvx\"\nenv = { \"A=B\" = \"x\" }\n")
                .contains("not a variable name")
        );
    }

    #[test]
    fn a_source_sets_a_url_or_a_command_and_only_a_url_takes_auth() {
        let refused = |text: &str| Mcp::validate_config(&config(text).unwrap()).unwrap_err();

        assert!(refused("").contains("set `url` for a remote server or `command`"));
        assert!(
            refused("url = \"https://mcp.example.com/mcp\"\ncommand = \"uvx\"\n")
                .contains("not both")
        );
        assert!(
            refused("command = \"uvx\"\nauth = { bearer = { env = \"T\" } }\n")
                .contains("apply only to a `url`")
        );
        assert!(
            refused("command = \"uvx\"\nregion = \"us-east-1\"\n")
                .contains("apply only to a `url`")
        );
        assert!(
            refused("command = \"uvx\"\nheaders = { X-Tenant = { env = \"T\" } }\n")
                .contains("apply only to a `url`"),
            "a local server has no headers"
        );
    }

    #[test]
    fn sigv4_on_a_host_that_names_no_region_and_a_bad_url_are_refused() {
        let signed = config("url = \"https://mcp.example.com/mcp\"\nauth = { sigv4 = {} }\n");
        let refused = Mcp::validate_config(&signed.unwrap()).unwrap_err();
        assert!(refused.contains("set `region`"), "{refused}");

        let named = config(
            "url = \"https://mcp.example.com/mcp\"\nauth = { sigv4 = {} }\nregion = \"eu-west-1\"\n",
        );
        assert!(Mcp::validate_config(&named.unwrap()).is_ok());
        let bad = config("url = \"not a url\"\n").unwrap();
        assert!(Mcp::validate_config(&bad).is_err());
    }

    #[tokio::test]
    async fn a_server_source_keeps_the_instructions_of_its_server_for_the_agent() {
        let handshake = |result: serde_json::Value| {
            let initialized =
                StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": result }));
            vec![initialized, StubResponse::accepted(), tools_list(json!([]))]
        };
        let said = StubEndpoint::serving(handshake(json!({
            "protocolVersion": "2025-06-18", "capabilities": {},
            "instructions": "Give each ticker in upper case."
        })))
        .await;
        let silent = StubEndpoint::mcp(vec![tools_list(json!([]))]).await;
        let started = async |stub: &StubEndpoint| {
            let config = config(&format!("url = \"{}/mcp\"\n", stub.base_url())).unwrap();
            let source = Mcp::init(config, &SharedClients::default()).await.unwrap();
            stash_backend::Mounted::new(source, stash_backend::Intervals::default(), &[])
        };

        let mounted = started(&said).await;
        assert_eq!(
            stash_backend::AnySource::instructions(&mounted).as_deref(),
            Some("Give each ticker in upper case.")
        );

        let mounted = started(&silent).await;
        assert_eq!(stash_backend::AnySource::instructions(&mounted), None);
    }

    #[tokio::test]
    async fn a_server_source_starts_with_each_of_its_tools_as_a_file() {
        let stub = StubEndpoint::mcp(vec![tools_list(json!([
            { "name": "search_issues", "description": "Find issues.", "inputSchema": { "type": "object" } },
            { "name": "get_issue" }
        ]))])
        .await;
        let config = config(&format!("url = \"{}/mcp\"\n", stub.base_url())).unwrap();

        let source = Mcp::init(config, &SharedClients::default()).await.unwrap();

        let mounted = stash_backend::Mounted::new(source, stash_backend::Intervals::default(), &[]);
        let tools = stash_backend::AnySource::tools(&mounted);
        let paths: Vec<String> = tools.iter().map(|tool| tool.schema_file()).collect();
        assert_eq!(
            paths,
            ["_tools/search_issues.json", "_tools/get_issue.json"]
        );
        let schema: serde_json::Value = serde_json::from_slice(&tools[0].schema).unwrap();
        assert_eq!(schema["inputSchema"], json!({ "type": "object" }));
        assert_eq!(tools[0].description.as_deref(), Some("Find issues."));
        for request in stub.requests() {
            assert_eq!(request.path, "/mcp");
            assert_eq!(request.header("authorization"), None);
        }
    }

    #[tokio::test]
    async fn each_request_to_a_server_carries_the_configured_headers() {
        let stub = StubEndpoint::mcp(vec![tools_list(json!([{ "name": "get_issue" }]))]).await;
        let dir = std::env::temp_dir().join(format!("stash-mcp-header-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("tenant");
        std::fs::write(&file, "acme").unwrap();
        let config = config(&format!(
            "url = \"{}/mcp\"\nheaders = {{ X-Tenant = {{ file = {:?} }} }}\n",
            stub.base_url(),
            file.display()
        ))
        .unwrap();

        Mcp::init(config, &SharedClients::default()).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let requests = stub.requests();
        assert!(!requests.is_empty());
        for request in requests {
            assert_eq!(request.header("x-tenant"), Some("acme"), "{}", request.path);
        }
    }

    #[tokio::test]
    async fn each_tool_is_listed_and_called_by_the_name_that_the_server_gave() {
        let stub = StubEndpoint::mcp(vec![
            tools_list(json!([{ "name": "search_issues" }, { "name": "t___Search" }])),
            StubResponse::json(json!({ "jsonrpc": "2.0", "id": 0, "result": { "content": [] } })),
        ])
        .await;
        let config = config(&format!("url = \"{}/mcp\"\n", stub.base_url())).unwrap();
        let source = Mcp::init(config, &SharedClients::default()).await.unwrap();

        let names: Vec<String> = source.tools().into_iter().map(|tool| tool.name).collect();
        let input = json!({ "q": 1 });
        let result = source
            .invoke(&Invocation {
                tool: "t___Search",
                stem: "t___Search",
                input: &input,
                at: std::time::SystemTime::UNIX_EPOCH,
            })
            .await
            .unwrap();

        assert_eq!(names, ["search_issues", "t___Search"]);
        assert!(result.failure.is_none());
        let call = stub.calls().last().unwrap().json();
        assert_eq!(
            call["params"],
            json!({ "name": "t___Search", "arguments": { "q": 1 } })
        );
    }

    #[tokio::test]
    async fn a_server_that_cannot_list_its_tools_fails_the_source() {
        let stub = StubEndpoint::mcp(vec![StubResponse::status(500, "down")]).await;
        let config = config(&format!("url = \"{}/mcp\"\n", stub.base_url())).unwrap();

        let error = Mcp::init(config, &SharedClients::default())
            .await
            .err()
            .unwrap();

        assert_eq!(error.kind, BackendErrorKind::Unavailable, "{error}");
    }

    #[tokio::test]
    async fn a_server_with_no_tools_starts_with_none() {
        let stub = StubEndpoint::mcp(vec![tools_list(json!([]))]).await;
        let config = config(&format!("url = \"{}/mcp\"\n", stub.base_url())).unwrap();

        let source = Mcp::init(config, &SharedClients::default()).await.unwrap();

        assert!(source.tools().is_empty());
    }
}
