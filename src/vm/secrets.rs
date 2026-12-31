//! Configure SmolVM's HTTPS interceptor. Only binding metadata and opaque
//! placeholders belong on the machine record, in a guest or in a checkpoint.
use crate::connections::Binding;
use crate::prelude::*;
use smolvm::{
    credentials::{CredentialBinding, CredentialPolicy},
    data::network::EgressPolicy,
    embedded::EmbeddedRuntime,
};
use std::io::{self, Read};

#[derive(Default, Deserialize)]
#[serde(transparent)]
pub(super) struct Bindings(Vec<Binding>);

impl Bindings {
    pub(super) fn read() -> Result<(Self, bool)> {
        #[derive(Deserialize)]
        struct Boot {
            bindings: Bindings,
            create: bool,
        }
        let mut input = Vec::new();
        io::stdin().take(2 * 1024 * 1024).read_to_end(&mut input)?;
        if input.is_empty() {
            return Ok((Self::default(), true)); // offline smoke test
        }
        let boot = serde_json::from_slice::<Boot>(&input)?;
        Ok((boot.bindings, boot.create))
    }

    fn policy(&self) -> Result<CredentialPolicy> {
        let mut policy = CredentialPolicy::default();
        for binding in &self.0 {
            ensure!(
                crate::connections::validate(&binding.name, &binding.host),
                "Invalid connection metadata."
            );
            policy.credentials.push(CredentialBinding {
                name: binding.name.clone(),
                environment_variable: binding.name.clone(),
                allowed_hosts: vec![binding.host.clone()],
                injection_location: Default::default(), // headers only
                methods: ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"]
                    .map(String::from)
                    .into(),
                set_header: None,
            });
        }
        policy.credentials.sort_by(|a, b| a.name.cmp(&b.name));
        policy.validate(None)?;
        Ok(policy)
    }

    pub(super) fn start(mut self, rt: &EmbeddedRuntime, name: &str, online: bool) -> Result<()> {
        if !online {
            self.0.clear();
        }
        let record = rt.machine_record(name)?.context("missing machine")?;
        let policy = self.policy()?;
        // Both modes keep the network device for the private app proxy.
        let egress = if online {
            EgressPolicy::allow_all()
        } else {
            EgressPolicy::deny_all()
        };
        let network_changed =
            !record.network || record.allowed_cidrs.as_deref().unwrap_or_default() != egress.cidrs;
        let changed = record.credential_policy.unwrap_or_default() != policy;
        // A process resumed from a paused VM keeps its original environment
        // and loaded trust roots. Changes to either require a cold start.
        if (changed || network_changed) && rt.is_running(name) {
            super::stop_connected(rt, name)?;
        }
        if !rt.is_running(name) {
            rt.set_egress_policy(name, &egress)?;
            if changed {
                rt.set_credential_bindings(name, policy, Default::default())?;
            }
            rt.connect_or_start_machine(name)?;
        }
        self.attach(rt, name)
    }

    pub(super) fn attach(self, rt: &EmbeddedRuntime, name: &str) -> Result<()> {
        // A restored VM may carry old bindings. Never hand a value to a
        // same-named binding for a different destination.
        let record = rt.machine_record(name)?.context("missing machine")?;
        ensure!(
            record.credential_policy.unwrap_or_default() == self.policy()?,
            "The machine's connections have changed."
        );
        if !self.0.is_empty() {
            // Supplying before launch would pass values via the detached host
            // process's environment. Use its private live handoff socket.
            ensure!(
                rt.is_running(name),
                "Machine stopped during connection setup."
            );
            rt.supply_credential_values(
                name,
                self.0.into_iter().map(|b| (b.name, b.secret)).collect(),
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(host: &str) -> Bindings {
        Bindings(vec![Binding {
            name: "SAMPLE_TOKEN".into(),
            host: host.into(),
            secret: "example-sensitive-value".into(),
        }])
    }

    #[test]
    fn credentials_are_header_only_and_scoped_to_one_exact_host() {
        let policy = sample("api.example.org").policy().unwrap();
        let binding = &policy.credentials[0];
        assert_eq!(binding.environment_variable, "SAMPLE_TOKEN");
        assert!(binding.injection_location.header);
        assert!(!binding.injection_location.body);
        assert!(binding.set_header.is_none());
        assert!(binding.allows_host("api.example.org"));
        assert!(!binding.allows_host("other.api.example.org"));
        assert!(
            !serde_json::to_string(&policy)
                .unwrap()
                .contains("example-sensitive-value")
        );
        assert!(sample("*.example.org").policy().is_err());
        assert!(sample("example.org:body").policy().is_err());
    }
}
