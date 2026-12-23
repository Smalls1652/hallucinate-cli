//! Launch the ACP agent with operator-selected settings.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, anyhow};
use clap::Args;
use hallucinate_agent::{
    acp,
    agent::{runtime::Agent, tools::script_tool::load_script_tools},
    ai::types::Model,
    config::{
        RuntimeOverrides,
        Settings,
        agent_config,
        create_provider,
        resolve_model,
        resolve_shell,
    },
};

/// Options for the ACP subprocess.
#[derive(Args, Debug, Clone)]
pub struct AcpArgs {
    /// Configured model ID or provider/model pair.
    #[arg(short, long)]
    pub model: Option<String>,

    /// Override the configured provider base URL.
    #[arg(long)]
    pub base_url: Option<String>,

    /// Allow configured tools, subject to settings and per-call client
    /// approval.
    #[arg(long)]
    pub tools: bool,
}

const STARTUP_ERROR: &str = "ACP startup failed; check local settings and model";

/// Serve ACP without resolving settings from a client-supplied directory.
pub(super) async fn acp_command(args: &AcpArgs) -> Result<()> {
    let launch_dir = std::env::current_dir().map_err(|_| anyhow!(STARTUP_ERROR))?;
    let settings = Settings::load_from(&launch_dir).map_err(|_| anyhow!(STARTUP_ERROR))?;

    let overrides = RuntimeOverrides {
        model: args.model.clone(),
        base_url: args.base_url.clone(),
        ..RuntimeOverrides::default()
    };

    let model = resolve_model(
        &settings,
        overrides.model.as_ref(),
        overrides.base_url.as_ref(),
    )
    .map_err(|_| anyhow!(STARTUP_ERROR))?;

    let tool_dir = if args.tools && settings.tools.enable {
        let path = launch_dir
            .canonicalize()
            .map_err(|_| anyhow!(STARTUP_ERROR))?;

        if path.to_str().is_none() {
            return Err(anyhow!(STARTUP_ERROR));
        }

        Some(path)
    } else {
        None
    };

    let factory_dir = tool_dir.clone();
    let factory = move || {
        let settings = settings.clone();
        let overrides = overrides.clone();
        let model = model.clone();
        let tool_dir = factory_dir.clone();

        async move {
            build_session_agent(&settings, &overrides, model, tool_dir)
                .await
                .map_err(|_| acp::Error::internal_error())
        }
    };

    acp::serve_stdio(factory, tool_dir)
        .await
        .map_err(|_| anyhow!("ACP connection failed"))
}

/// Build an isolated runtime. With no tool directory, the default system
/// prompt assembly does not read project instructions or include a cwd.
async fn build_session_agent(
    settings: &Settings,
    overrides: &RuntimeOverrides,
    model: Model,
    tool_dir: Option<PathBuf>,
) -> Result<Agent> {
    let provider = create_provider(settings, overrides, &model)?;

    let mut config = agent_config(settings, &model, overrides);
    config.enable_compaction = false;
    config.enable_tools = tool_dir.is_some();

    let mut agent = Agent::new(provider, model, config);

    if let Some(path) = tool_dir.as_deref() {
        let cwd = path.to_str().ok_or_else(|| anyhow!(STARTUP_ERROR))?;
        agent = agent.with_cwd(cwd.to_owned());
        register_tools(&mut agent, settings, path).await?;
    }

    Ok(agent)
}

/// Register only operator-configured tools and apply the tool filters.
async fn register_tools(
    agent: &mut Agent,
    settings: &Settings,
    launch_dir: &Path,
) -> Result<()> {
    let mut builtin = settings.tools.builtin.clone();
    builtin.shell.shell = resolve_shell(settings, None);

    agent.add_builtin_tools(builtin.to_tool_list());
    agent.add_mcp_servers(&settings.tools.mcp_servers).await?;

    let scripts = load_script_tools(launch_dir, settings.tools.enable_global_script_tools);

    for tool in scripts.tools {
        agent.add_tool_checked(Arc::new(tool))?;
    }

    agent.disable_tools();

    Ok(())
}
