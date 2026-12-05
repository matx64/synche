use crate::identity::TrustStore;
use crate::model::DeviceId;
use crate::net::link::Link;
use crate::net::messages::Close;
use crate::net::registry::SessionSet;
use crate::net::session::{FileServer, FolderExchange, SessionConfig, SessionDeps, SessionEnd};
use crate::net::session_types::CloseSignal;
use crate::net::sim::{Sabotage, SimLink, SimPair};
use crate::store::Store;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

#[derive(Clone)]
pub struct Endpoint {
    pub name: String,
    pub device: DeviceId,
    pub instance: [u8; 16],
    pub store: Arc<Store>,
    pub trust: Arc<TrustStore>,
    pub folders: Arc<dyn FolderExchange>,
    pub files: Arc<dyn FileServer>,
    pub sessions: Arc<SessionSet>,
    pub close_signal: CloseSignal,
}

impl Endpoint {
    fn deps(&self) -> SessionDeps {
        SessionDeps {
            trust: self.trust.clone(),
            store: self.store.clone(),
            folders: self.folders.clone(),
            files: self.files.clone(),
            sessions: self.sessions.clone(),
            close_signal: self.close_signal.clone(),
            config: SessionConfig {
                device_name: self.name.clone(),
                instance: self.instance,
                ..SessionConfig::default()
            },
            admitted: None,
        }
    }
}

type Pair = (usize, usize);

#[derive(Default)]
struct Wiring {
    endpoints: HashMap<usize, Endpoint>,
    wanted: HashSet<Pair>,
    partitioned: HashSet<Pair>,
    links: HashMap<Pair, (Arc<SimLink>, Arc<SimLink>)>,
    sabotage: HashMap<(usize, usize), Sabotage>,
    ends: Vec<(usize, usize, SessionEnd)>,
    seed: u64,
}

#[derive(Default)]
pub struct SimNet {
    wiring: StdMutex<Wiring>,
}

fn pair_key(a: usize, b: usize) -> Pair {
    (a.min(b), a.max(b))
}

pub fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut mixed = *state;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^ (mixed >> 31)
}

impl SimNet {
    pub fn new(seed: u64) -> Arc<Self> {
        let net = Self::default();
        net.wiring.lock().expect("sim net lock").seed = seed;
        Arc::new(net)
    }

    fn with<T>(&self, apply: impl FnOnce(&mut Wiring) -> T) -> T {
        apply(&mut self.wiring.lock().expect("sim net lock"))
    }

    pub fn attach(&self, node: usize, endpoint: Endpoint) {
        self.with(|wiring| wiring.endpoints.insert(node, endpoint));
    }

    pub fn detach(&self, node: usize) {
        self.with(|wiring| {
            wiring.endpoints.remove(&node);
            for (pair, links) in &wiring.links {
                if pair.0 == node || pair.1 == node {
                    links.0.close();
                    links.1.close();
                }
            }
        });
    }

    pub fn sever(&self, node: usize) {
        self.with(|wiring| {
            wiring.endpoints.remove(&node);
        });
    }

    pub fn busy(&self, node: usize) -> bool {
        self.with(|wiring| wiring.links.keys().any(|p| p.0 == node || p.1 == node))
    }

    pub fn wire_activity(&self) -> u64 {
        self.with(|wiring| {
            wiring
                .links
                .values()
                .map(|(dialer, acceptor)| dialer.wire_activity() + acceptor.wire_activity())
                .sum()
        })
    }

    pub fn connect(self: &Arc<Self>, a: usize, b: usize) {
        let pair = pair_key(a, b);
        if self.with(|wiring| wiring.wanted.insert(pair)) {
            tokio::spawn(supervise(self.clone(), pair));
        }
    }

    pub fn disconnect(&self, a: usize, b: usize) {
        self.with(|wiring| wiring.wanted.remove(&pair_key(a, b)));
        self.drop_connection(a, b);
    }

    pub fn drop_connection(&self, a: usize, b: usize) {
        self.with(|wiring| {
            if let Some(links) = wiring.links.get(&pair_key(a, b)) {
                links.0.close();
                links.1.close();
            }
        });
    }

    pub fn partition(&self, a: usize, b: usize) {
        self.with(|wiring| wiring.partitioned.insert(pair_key(a, b)));
        self.drop_connection(a, b);
    }

    pub fn heal(&self, a: usize, b: usize) {
        self.with(|wiring| wiring.partitioned.remove(&pair_key(a, b)));
    }

    pub fn set_sabotage(&self, from: usize, to: usize, sabotage: Option<Sabotage>) {
        self.with(|wiring| match sabotage {
            Some(sabotage) => {
                wiring.sabotage.insert((from, to), sabotage);
                if let Some(links) = wiring.links.get(&pair_key(from, to)) {
                    let link = if from < to { &links.0 } else { &links.1 };
                    link.set_outbound(sabotage);
                }
            }
            None => {
                wiring.sabotage.remove(&(from, to));
                if let Some(links) = wiring.links.get(&pair_key(from, to)) {
                    let link = if from < to { &links.0 } else { &links.1 };
                    link.set_outbound(Sabotage::default());
                }
            }
        });
    }

    pub fn expected_pairs(&self) -> Vec<Pair> {
        self.with(|wiring| {
            wiring
                .wanted
                .iter()
                .filter(|pair| !wiring.partitioned.contains(pair))
                .filter(|pair| {
                    wiring.endpoints.contains_key(&pair.0) && wiring.endpoints.contains_key(&pair.1)
                })
                .copied()
                .collect()
        })
    }

    pub fn ends(&self) -> Vec<(usize, usize, SessionEnd)> {
        self.with(|wiring| wiring.ends.clone())
    }

    pub fn closes_sent(&self, close: &Close) -> usize {
        self.ends()
            .iter()
            .filter(|(_, _, end)| end.sent.as_ref() == Some(close))
            .count()
    }

    fn form(&self, pair: Pair) -> Option<(Endpoint, Endpoint, Arc<SimLink>, Arc<SimLink>)> {
        self.with(|wiring| {
            if wiring.partitioned.contains(&pair) || wiring.links.contains_key(&pair) {
                return None;
            }
            let a = wiring.endpoints.get(&pair.0)?.clone();
            let b = wiring.endpoints.get(&pair.1)?.clone();
            let SimPair { dialer, acceptor } = crate::net::sim::pair();
            let (dialer, acceptor) = (Arc::new(dialer), Arc::new(acceptor));
            for (link, direction) in [(&dialer, pair), (&acceptor, (pair.1, pair.0))] {
                let mut sabotage = wiring.sabotage.get(&direction).copied().unwrap_or_default();
                sabotage.jitter_seed = Some(next_random(&mut wiring.seed));
                link.set_outbound(sabotage);
            }
            wiring
                .links
                .insert(pair, (dialer.clone(), acceptor.clone()));
            Some((a, b, dialer, acceptor))
        })
    }
}

async fn supervise(net: Arc<SimNet>, pair: Pair) {
    while net.with(|wiring| wiring.wanted.contains(&pair)) {
        if let Some((a, b, dialer, acceptor)) = net.form(pair) {
            let dialer: Arc<dyn Link> = dialer;
            let acceptor: Arc<dyn Link> = acceptor;
            let first = tokio::spawn(crate::net::session::run(dialer, b.device, true, a.deps()));
            let second = tokio::spawn(crate::net::session::run(
                acceptor,
                a.device,
                false,
                b.deps(),
            ));
            drop((a, b));
            let first = first.await.unwrap_or_default();
            let second = second.await.unwrap_or_default();
            net.with(|wiring| {
                if let Some(links) = wiring.links.remove(&pair) {
                    links.0.close();
                    links.1.close();
                }
                wiring.ends.push((pair.0, pair.1, first));
                wiring.ends.push((pair.1, pair.0, second));
            });
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
