//! Permissions: what an account may do to each model.

use std::collections::{BTreeSet, HashMap};

/// Something an account can be allowed to do to a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// See the list and individual records.
    View,
    /// Create records.
    Add,
    /// Edit existing records.
    Change,
    /// Delete records.
    Delete,
}

impl Action {
    /// Every action, in the order they are shown.
    pub const ALL: [Self; 4] = [Self::View, Self::Add, Self::Change, Self::Delete];

    /// The name stored in the database and used in forms: `view`, `add`, `change`, `delete`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Add => "add",
            Self::Change => "change",
            Self::Delete => "delete",
        }
    }

    /// The reverse of [`Action::as_str`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.as_str() == name)
    }

    fn bit(self) -> u8 {
        match self {
            Self::View => 1,
            Self::Add => 2,
            Self::Change => 4,
            Self::Delete => 8,
        }
    }
}

/// What one account may do. Returned by [`crate::UserStore::access`] for every request.
///
/// A superuser may do everything. Anyone else may do exactly what was granted, with one
/// addition: whoever may change a model may also view it.
///
/// ```
/// use cadmus::{Access, Action};
///
/// let editor = Access::none().grant("post", Action::Change).grant("post", Action::Add);
/// assert!(editor.allows("post", Action::View));
/// assert!(!editor.allows("post", Action::Delete));
/// assert!(!editor.allows("author", Action::View));
/// assert!(Access::superuser().allows("author", Action::Delete));
/// ```
#[derive(Debug, Clone, Default)]
pub struct Access {
    superuser: bool,
    /// Kept out of the admin: the account logs in through the API only.
    api_only: bool,
    /// Model slug to a bit set of granted actions.
    grants: HashMap<String, u8>,
    /// Model slug to actions nobody may take, superusers included (read-only models).
    withheld: HashMap<String, u8>,
    /// Model slug to the custom permissions granted on it (see
    /// [`crate::ModelOptions::permission`]).
    custom: HashMap<String, BTreeSet<String>>,
}

impl Access {
    /// May do everything, including managing accounts.
    #[must_use]
    pub fn superuser() -> Self {
        Self {
            superuser: true,
            ..Self::default()
        }
    }

    /// May log in but do nothing, until permissions are added with [`Access::grant`].
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Adds one permission. `model` is the model's URL name (its table name by default); file
    /// uploads use `files`.
    #[must_use]
    pub fn grant(mut self, model: impl Into<String>, action: Action) -> Self {
        *self.grants.entry(model.into()).or_default() |= action.bit();
        self
    }

    /// Adds a permission by name: `view`, `add`, `change` or `delete` as with
    /// [`Access::grant`], or one of the model's own (see [`crate::ModelOptions::permission`]).
    ///
    /// ```
    /// use cadmus::{Access, Action};
    ///
    /// let billing = Access::none().grant_permission("invoice", "settle");
    /// assert!(billing.has_permission("invoice", "settle"));
    /// assert!(!billing.has_permission("invoice", "refund"));
    /// assert!(!billing.allows("invoice", Action::Change));
    /// assert!(Access::superuser().has_permission("invoice", "refund"));
    /// ```
    #[must_use]
    pub fn grant_permission(self, model: impl Into<String>, name: &str) -> Self {
        match Action::parse(name) {
            Some(action) => self.grant(model, action),
            None => {
                let mut access = self;
                access
                    .custom
                    .entry(model.into())
                    .or_default()
                    .insert(name.to_owned());
                access
            }
        }
    }

    /// Whether the permission named `name` on `model` is allowed: a built-in action as
    /// [`Access::allows`] decides, or one of the model's own, which superusers have and
    /// others only if granted.
    #[must_use]
    pub fn has_permission(&self, model: &str, name: &str) -> bool {
        match Action::parse(name) {
            Some(action) => self.allows(model, action),
            None => {
                self.superuser
                    || self
                        .custom
                        .get(model)
                        .is_some_and(|names| names.contains(name))
            }
        }
    }

    /// Keeps the account out of the admin: it may still log in through the REST API and your
    /// own routes, with the same permissions. Accounts that are not staff get this.
    #[must_use]
    pub fn api_only(mut self) -> Self {
        self.api_only = true;
        self
    }

    /// Whether this is a superuser.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.superuser
    }

    /// Whether the account may use the admin (staff), not only the API.
    #[must_use]
    pub fn is_staff(&self) -> bool {
        !self.api_only
    }

    /// Text that is the same for the same permissions and changes when any of them changes,
    /// whatever order they were granted in: part of the route cache's keys.
    pub(crate) fn fingerprint(&self) -> String {
        use std::fmt::Write as _;
        fn sorted(map: &HashMap<String, u8>) -> Vec<(&String, &u8)> {
            let mut pairs: Vec<(&String, &u8)> = map.iter().filter(|(_, b)| **b != 0).collect();
            pairs.sort();
            pairs
        }
        let mut text = format!("{}{}", u8::from(self.superuser), u8::from(self.api_only));
        for (model, bits) in sorted(&self.grants) {
            let _ = write!(text, "|g{model}:{bits}");
        }
        for (model, bits) in sorted(&self.withheld) {
            let _ = write!(text, "|w{model}:{bits}");
        }
        let mut custom: Vec<(&String, &BTreeSet<String>)> = self.custom.iter().collect();
        custom.sort();
        for (model, names) in custom {
            for name in names {
                let _ = write!(text, "|c{model}:{name}");
            }
        }
        text
    }

    /// Whether `action` on `model` is allowed.
    #[must_use]
    pub fn allows(&self, model: &str, action: Action) -> bool {
        if self.withheld.get(model).copied().unwrap_or(0) & action.bit() != 0 {
            return false;
        }
        if self.superuser {
            return true;
        }
        let granted = self.grants.get(model).copied().unwrap_or(0);
        let implied = if action == Action::View {
            Action::Change.bit()
        } else {
            0
        };
        granted & (action.bit() | implied) != 0
    }

    /// Takes away adding, changing and deleting rows of `model`, whatever was granted.
    pub(crate) fn withhold_writes(&mut self, model: &str) {
        *self.withheld.entry(model.to_owned()).or_default() |=
            Action::Add.bit() | Action::Change.bit() | Action::Delete.bit();
    }

    /// Whether the permission named `name` was granted directly, ignoring superuser status
    /// and implied permissions. This is what the account forms show.
    pub(crate) fn granted(&self, model: &str, name: &str) -> bool {
        match Action::parse(name) {
            Some(action) => self.grants.get(model).copied().unwrap_or(0) & action.bit() != 0,
            None => self
                .custom
                .get(model)
                .is_some_and(|names| names.contains(name)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fingerprint_follows_the_permissions_not_their_order() {
        let one = Access::none()
            .grant("post", Action::View)
            .grant("author", Action::Change)
            .grant_permission("invoice", "settle");
        let same = Access::none()
            .grant_permission("invoice", "settle")
            .grant("author", Action::Change)
            .grant("post", Action::View);
        assert_eq!(one.fingerprint(), same.fingerprint());
        let more = same.clone().grant("post", Action::Delete);
        assert_ne!(one.fingerprint(), more.fingerprint());
        assert_ne!(one.fingerprint(), one.clone().api_only().fingerprint());
        assert_ne!(
            Access::none().fingerprint(),
            Access::superuser().fingerprint()
        );
        let mut read_only = one.clone();
        read_only.withhold_writes("post");
        assert_ne!(one.fingerprint(), read_only.fingerprint());
    }
}
