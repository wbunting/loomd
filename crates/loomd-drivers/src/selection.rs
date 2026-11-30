use std::sync::Arc;

use loomd_core::{
    Config, DriverFactory, DriverKind, DriverSession, Result, RuntimeEvent, SessionStartOptions,
};
use loomd_pi_compat::{BridgeAction, PiCompatRegistry, PiExtensionBridge};
use tokio::sync::mpsc;

pub struct StartedSession {
    pub driver: Arc<dyn DriverSession>,
    pub events: mpsc::UnboundedReceiver<RuntimeEvent>,
    pub kind: Option<DriverKind>,
    pub bridge: Option<Arc<PiExtensionBridge>>,
    pub bridge_events: Option<mpsc::UnboundedReceiver<BridgeAction>>,
}

/// The same selection/launch path for interactive, headless and proxied sessions.
pub async fn start_selected(
    config: &Config,
    factory: &Arc<dyn DriverFactory>,
    compat: &PiCompatRegistry,
    mut opts: SessionStartOptions,
) -> Result<StartedSession> {
    if opts.provider_name == "auto" {
        let (driver, events) = super::auto::start(config, factory.clone(), compat, opts).await?;
        return Ok(StartedSession {
            driver,
            events,
            kind: None,
            bridge: None,
            bridge_events: None,
        });
    }
    let name = opts.provider_name.clone();
    let cfg = config.provider(&name)?;
    opts.model = opts
        .model
        .or_else(|| cfg.model.clone())
        .or_else(|| config.defaults.model.clone());
    let pair = compat
        .prepare_session(&config.pi_compat, cfg.driver, &mut opts)
        .await;
    let (bridge, bridge_events) = pair.map_or((None, None), |(b, rx)| (Some(b), Some(rx)));
    match factory.start(&name, cfg, opts).await {
        Ok((driver, events)) => Ok(StartedSession {
            driver,
            events,
            kind: Some(cfg.driver),
            bridge,
            bridge_events,
        }),
        Err(err) => {
            if let Some(b) = bridge {
                b.shutdown().await;
            }
            Err(err)
        }
    }
}
