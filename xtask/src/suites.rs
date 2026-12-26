use crate::model::{CaseSpec, SuiteName, TransportMode, VerificationPolicy};
use anyhow::{Result, bail};

pub const DEFAULT_ARTICLE_BYTES: usize = 786_432;

struct CaseSeed {
    name: &'static str,
    transport: TransportMode,
    proxy_threads: usize,
    backend_connections: usize,
    clients: usize,
    transfer_gib: u64,
    pipeline_depth: usize,
    default_pairs: usize,
    verification: VerificationPolicy,
}

impl CaseSeed {
    fn into_spec(self) -> CaseSpec {
        let warmup_gib = if self.transfer_gib >= 20 { 2 } else { 1 };
        CaseSpec {
            name: self.name.to_owned(),
            transport: self.transport,
            proxy_threads: self.proxy_threads,
            backend_connections: self.backend_connections,
            clients: self.clients,
            upstream_threads: 8,
            client_threads: self.proxy_threads.clamp(1, 8),
            pipeline_depth: self.pipeline_depth,
            article_bytes: DEFAULT_ARTICLE_BYTES,
            transfer_gib: self.transfer_gib,
            warmup_gib,
            default_pairs: self.default_pairs,
            verification: self.verification,
            command_mix: "article".to_owned(),
        }
    }
}

pub fn all_known_cases() -> Vec<CaseSpec> {
    [
        CaseSeed {
            name: "plain-1-1-1",
            transport: TransportMode::Plain,
            proxy_threads: 1,
            backend_connections: 1,
            clients: 1,
            transfer_gib: 10,
            pipeline_depth: 32,
            default_pairs: 5,
            verification: VerificationPolicy::None,
        },
        CaseSeed {
            name: "plain-4-16-16",
            transport: TransportMode::Plain,
            proxy_threads: 4,
            backend_connections: 16,
            clients: 16,
            transfer_gib: 20,
            pipeline_depth: 32,
            default_pairs: 5,
            verification: VerificationPolicy::None,
        },
        CaseSeed {
            name: "plain-4-16-64",
            transport: TransportMode::Plain,
            proxy_threads: 4,
            backend_connections: 16,
            clients: 64,
            transfer_gib: 20,
            pipeline_depth: 32,
            default_pairs: 5,
            verification: VerificationPolicy::None,
        },
        CaseSeed {
            name: "plain-8-32-32",
            transport: TransportMode::Plain,
            proxy_threads: 8,
            backend_connections: 32,
            clients: 32,
            transfer_gib: 100,
            pipeline_depth: 32,
            default_pairs: 5,
            verification: VerificationPolicy::None,
        },
        CaseSeed {
            name: "tls-1-1-1",
            transport: TransportMode::Tls,
            proxy_threads: 1,
            backend_connections: 1,
            clients: 1,
            transfer_gib: 10,
            pipeline_depth: 32,
            default_pairs: 5,
            verification: VerificationPolicy::None,
        },
        CaseSeed {
            name: "tls-1-1-1-d1",
            transport: TransportMode::Tls,
            proxy_threads: 1,
            backend_connections: 1,
            clients: 1,
            transfer_gib: 2,
            pipeline_depth: 1,
            default_pairs: 5,
            verification: VerificationPolicy::None,
        },
        CaseSeed {
            name: "tls-4-16-16",
            transport: TransportMode::Tls,
            proxy_threads: 4,
            backend_connections: 16,
            clients: 16,
            transfer_gib: 10,
            pipeline_depth: 32,
            default_pairs: 5,
            verification: VerificationPolicy::None,
        },
        CaseSeed {
            name: "tls-8-32-32",
            transport: TransportMode::Tls,
            proxy_threads: 8,
            backend_connections: 32,
            clients: 32,
            transfer_gib: 10,
            pipeline_depth: 32,
            default_pairs: 5,
            verification: VerificationPolicy::None,
        },
        CaseSeed {
            name: "verify-4-16-16",
            transport: TransportMode::Plain,
            proxy_threads: 4,
            backend_connections: 16,
            clients: 16,
            transfer_gib: 5,
            pipeline_depth: 32,
            default_pairs: 1,
            verification: VerificationPolicy::Full,
        },
    ]
    .into_iter()
    .map(CaseSeed::into_spec)
    .collect()
}

pub fn resolve_cases(
    suite: SuiteName,
    explicit_cases: &[String],
    pairs_override: Option<usize>,
    verify_override: Option<VerificationPolicy>,
) -> Result<Vec<CaseSpec>> {
    let catalog = all_known_cases();
    let mut selected: Vec<CaseSpec> = if explicit_cases.is_empty() {
        let names: &[&str] = match suite {
            SuiteName::Quick => &["plain-8-32-32", "tls-4-16-16"],
            SuiteName::Standard => &[
                "plain-1-1-1",
                "plain-4-16-16",
                "plain-8-32-32",
                "tls-1-1-1",
                "tls-4-16-16",
            ],
            SuiteName::Full => &[
                "plain-1-1-1",
                "plain-4-16-16",
                "plain-4-16-64",
                "plain-8-32-32",
                "tls-1-1-1",
                "tls-1-1-1-d1",
                "tls-4-16-16",
                "tls-8-32-32",
                "verify-4-16-16",
            ],
            SuiteName::Plain => &["plain-1-1-1", "plain-4-16-16", "plain-8-32-32"],
            SuiteName::Tls => &["tls-1-1-1", "tls-4-16-16"],
        };
        names
            .iter()
            .map(|name| {
                let mut spec = catalog
                    .iter()
                    .find(|c| c.name == *name)
                    .expect("built-in suite case must exist")
                    .clone();
                if suite == SuiteName::Quick {
                    spec.default_pairs = 3;
                    if spec.name == "plain-8-32-32" {
                        spec.transfer_gib = 50;
                    }
                }
                spec
            })
            .collect()
    } else {
        let mut out = Vec::with_capacity(explicit_cases.len());
        for name in explicit_cases {
            let Some(found) = catalog.iter().find(|c| c.name == *name) else {
                let valid = catalog
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!("unknown benchmark case '{name}'; valid cases: {valid}");
            };
            out.push(found.clone());
        }
        out
    };

    for case in &mut selected {
        if let Some(pairs) = pairs_override {
            if pairs == 0 {
                bail!("--pairs must be at least 1");
            }
            case.default_pairs = pairs;
        }
        if let Some(verify) = verify_override {
            case.verification = verify;
        }
    }

    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_suite_uses_three_pairs_and_50g_peak() {
        let cases = resolve_cases(SuiteName::Quick, &[], None, None).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].name, "plain-8-32-32");
        assert_eq!(cases[0].transfer_gib, 50);
        assert_eq!(cases[0].default_pairs, 3);
        assert_eq!(cases[1].name, "tls-4-16-16");
        assert_eq!(cases[1].default_pairs, 3);
    }

    #[test]
    fn unknown_case_returns_helpful_error() {
        let err = resolve_cases(SuiteName::Standard, &["bogus".to_owned()], None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown benchmark case 'bogus'"));
        assert!(err.contains("plain-8-32-32"));
    }
}
