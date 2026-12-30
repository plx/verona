//! Resolve package dependencies at registration, before publishing a refresh (#1580).
//!
//! A resource cycle is invalid even if it stays inside one package. A cycle of
//! whole-package dependencies also prevents computing a revision, even when
//! the individual resource links happen to form two disconnected paths.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
};
use verona_config::{
    packages::PackageInventory,
    resources::{BindingError, ResourceBindings},
};
use verona_types::resource::{ResourceLabel, ResourcePackage};

const MAX_LINKS: usize = 4096;
const MAX_DEPTH: usize = 32;

/// The declared package graph could not be resolved.
#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    /// A reference is unavailable or does not have the required kind.
    #[error("cannot resolve resource dependency {chain}")]
    Reference {
        /// Only bounded logical names, never filenames or declaration bodies.
        chain: String,
        /// The binding decision.
        #[source]
        source: BindingError,
    },
    /// A declaration depends on itself directly or through other resources.
    #[error("cyclic resource dependencies at {0}")]
    Cycle(String),
    /// The graph is too large or its longest chain is too deep.
    #[error("resource dependency limit exceeded")]
    Limit,
}

#[derive(Clone, Debug)]
pub(super) struct Graph {
    pub(super) links: BTreeMap<ResourceLabel, BTreeSet<ResourceLabel>>,
    pub(super) order: Vec<ResourcePackage>,
}

impl Graph {
    pub(super) fn resolve(
        inventory: &PackageInventory,
        bindings: &ResourceBindings,
    ) -> Result<Self, GraphError> {
        let mut links = BTreeMap::new();
        let mut packages = BTreeMap::new();
        let mut count = 0;
        for (id, package) in inventory.packages() {
            let mut external = BTreeSet::new();
            for (name, declaration) in package.resources() {
                count += 1 + declaration.dependencies.len();
                if count > MAX_LINKS {
                    return Err(GraphError::Limit);
                }
                let owner = id.label(name.clone());
                let mut targets = BTreeSet::new();
                for dependency in &declaration.dependencies {
                    let label = bindings
                        .resolve(Some(id), dependency.label.clone(), dependency.kind)
                        .map_err(|source| GraphError::Reference {
                            chain: match dependency.label.clone().expand(Some(id)) {
                                Ok(target) => format!("{} -> {}", short(&owner), short(&target)),
                                // Expansion has no target to report. Keep the original error.
                                Err(_) => short(&owner),
                            },
                            source,
                        })?;
                    if label.package != *id {
                        external.insert(label.package.clone());
                    }
                    targets.insert(label);
                }
                links.insert(owner, targets);
            }
            packages.insert(id.clone(), external);
        }
        ordered(&links)?;
        Ok(Self {
            links,
            order: ordered(&packages)?,
        })
    }
}

fn short(name: &impl Display) -> String {
    name.to_string().chars().take(64).collect()
}

/// Remove one complete layer at a time. This bounds a long chain even if a
/// dependency sorts before its users, without recursing on untrusted input.
fn ordered<T: Ord + Clone + Display>(
    graph: &BTreeMap<T, BTreeSet<T>>,
) -> Result<Vec<T>, GraphError> {
    let mut remaining: BTreeSet<_> = graph.keys().collect();
    let mut order = Vec::with_capacity(remaining.len());
    for _ in 0..MAX_DEPTH {
        if remaining.is_empty() {
            break;
        }
        let ready: Vec<_> = remaining
            .iter()
            .copied()
            .filter(|node| graph[*node].iter().all(|next| !remaining.contains(next)))
            .collect();
        if ready.is_empty() {
            let mut path = Vec::new();
            let mut next = remaining.first().copied();
            while let Some(node) = next {
                let repeated = path.contains(&node);
                path.push(node);
                if repeated || path.len() == 5 {
                    break;
                }
                next = graph[node]
                    .iter()
                    .find(|target| remaining.contains(*target));
            }
            return Err(GraphError::Cycle(
                path.into_iter().map(short).collect::<Vec<_>>().join(" -> "),
            ));
        }
        for node in ready {
            remaining.remove(node);
            order.push(node.clone());
        }
    }
    if !remaining.is_empty() {
        return Err(GraphError::Limit);
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependency_depth_counts_the_longest_chain_in_either_sort_order() {
        for reverse in [false, true] {
            for nodes in [MAX_DEPTH, MAX_DEPTH + 1] {
                let id = |i| if reverse { nodes - i } else { i };
                let graph = (0..nodes)
                    .map(|i| {
                        let dependencies = (i > 0).then(|| id(i - 1)).into_iter().collect();
                        (id(i), dependencies)
                    })
                    .collect();
                match ordered(&graph) {
                    Ok(order) => assert_eq!(order, (0..MAX_DEPTH).map(id).collect::<Vec<_>>()),
                    Err(GraphError::Limit) => assert_eq!(nodes, MAX_DEPTH + 1),
                    Err(error) => panic!("{error}"),
                }
            }
        }
    }
}
