// SPDX-License-Identifier: GPL-3.0-or-later
//! Names for user ids, from this machine's `/etc/passwd`: users that come
//! from elsewhere (LDAP, say) keep their number, and so does every user
//! of another host, where the same number is someone else.

use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct Users(HashMap<u32, String>);

impl Users {
    pub fn of_this_machine() -> Self {
        std::fs::read("/etc/passwd")
            .map(|bytes| Self::parse(&String::from_utf8_lossy(&bytes)))
            .unwrap_or_default()
    }

    fn parse(passwd: &str) -> Self {
        let mut names = HashMap::new();
        for line in passwd.lines() {
            let mut fields = line.split(':');
            if let (Some(name), Some(_), Some(uid)) = (fields.next(), fields.next(), fields.next())
                && let Ok(uid) = uid.parse()
            {
                // The first of two with the same id, as the system does.
                names.entry(uid).or_insert_with(|| name.to_owned());
            }
        }
        Self(names)
    }

    pub fn name(&self, uid: u32) -> String {
        self.0.get(&uid).cloned().unwrap_or_else(|| uid.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_have_the_name_of_the_first_line_with_them() {
        let users = Users::parse("root:x:0:0::/root:/bin/sh\ntoor:x:0:0::/:\nbad\na:x:y:\n");
        assert_eq!(users.name(0), "root");
        assert_eq!(users.name(1000), "1000");
    }
}
