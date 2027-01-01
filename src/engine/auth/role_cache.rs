//! Bounded thread-local role closures. Keys retain only weak catalog roots;
//! cached closures own their governor charge and cannot keep old catalogs alive.
use super::*;
use crate::engine::executor::mem_budget::{ControlledMemoryCategory, ControlledMemoryCharge};
use std::cell::RefCell;
use std::sync::Weak;
struct Closure {
    roles: BTreeSet<AccountKey>,
    _charge: ControlledMemoryCharge,
}
// The incremental index replaces exactly the affected target lists. Keep
// weak identities (including absent lists) in principal + sorted role order.
type Incoming = Weak<Vec<(usize, Arc<RoleEdge>)>>;
struct Entry {
    incoming: Option<Vec<Option<Incoming>>>,
    graph: Weak<()>,
    accounts: Weak<imbl::OrdMap<String, UserAccount>>,
    policy: PolicySnapshot,
    principal: AccountKey,
    seed: AuthCow<BTreeSet<AccountKey>>,
    closure: Arc<Closure>,
}
fn indexed(auth: &AuthCatalog) -> bool {
    auth.indexes.indexed && auth.indexes.role_revision == auth.role_edges.revision()
}

impl Entry {
    fn graph_matches(&self, auth: &AuthCatalog) -> bool {
        if auth.role_edges.same_storage(&self.graph) {
            return true;
        }
        let Some(incoming) = &self.incoming else {
            return false;
        };
        indexed(auth)
            && std::iter::once(&self.principal)
                .chain(&self.closure.roles)
                .zip(incoming)
                .all(
                    |(key, prior)| match (auth.indexes.roles_by_target.get(key), prior) {
                        (None, None) => true,
                        (Some(list), Some(old)) => Arc::as_ptr(list) == old.as_ptr(),
                        _ => false,
                    },
                )
    }
}

thread_local! { static CACHE: RefCell<VecDeque<Entry>> = const { RefCell::new(VecDeque::new()) }; }
pub(super) fn with_roles<R>(
    auth: &AuthCatalog,
    ctx: &AuthorizationContext,
    f: impl FnOnce(&BTreeSet<AccountKey>) -> R,
) -> R {
    if ctx.active_roles.is_empty() {
        return f(&BTreeSet::new());
    }
    let policy = PolicySnapshot::capture();
    let hit = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let index = cache.iter().position(|entry| {
            entry.policy == policy
                && auth.accounts.same_storage(&entry.accounts)
                && entry.principal == ctx.authenticated_as
                && entry.seed == ctx.active_roles
                && entry.graph_matches(auth)
        })?;
        let mut entry = cache.remove(index).unwrap();
        if !auth.role_edges.same_storage(&entry.graph) {
            entry.graph = auth.role_edges.weak();
        }
        let result = entry.closure.clone();
        cache.push_front(entry);
        Some(result)
    });
    if let Some(hit) = hit {
        stats::Event::RoleHit.add(1);
        return f(&hit.roles);
    }
    stats::Event::RoleMiss.add(1);
    let roles = auth.compute_effective_roles(ctx);
    let bytes = 4 * std::mem::size_of::<Entry>()
        + std::mem::size_of::<Closure>()
        + (1 + roles.len()) * std::mem::size_of::<Option<Incoming>>()
        + roles
            .iter()
            .map(|r| 128 + r.user.capacity() + r.host.capacity())
            .sum::<usize>()
        + ctx.authenticated_as.user.capacity()
        + ctx.authenticated_as.host.capacity();
    let Some(charge) =
        ControlledMemoryCharge::try_new_optional(ControlledMemoryCategory::SystemMetadata, bytes)
    else {
        return f(&roles);
    };
    let incoming = indexed(auth).then(|| {
        std::iter::once(&ctx.authenticated_as)
            .chain(&roles)
            .map(|k| auth.indexes.roles_by_target.get(k).map(Arc::downgrade))
            .collect()
    });
    let closure = Arc::new(Closure {
        roles,
        _charge: charge,
    });
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() == 64 {
            cache.pop_back();
        }
        cache.push_front(Entry {
            incoming,
            graph: auth.role_edges.weak(),
            accounts: auth.accounts.weak(),
            policy,
            principal: ctx.authenticated_as.clone(),
            seed: ctx.active_roles.clone(),
            closure: closure.clone(),
        });
    });
    f(&closure.roles)
}
