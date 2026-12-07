//! User and group id lookup.
//!
//! House metadata accepts either a name or a numeric id. Names are resolved
//! from `/etc/passwd` and `/etc/group`; numeric ids are used as-is.

use std::error::Error;
use std::fs;

pub fn user_id(name: &str) -> Result<u32, Box<dyn Error>> {
    if let Ok(id) = name.parse() {
        return Ok(id);
    }

    let passwd = fs::read_to_string("/etc/passwd")?;
    parse_user_id(&passwd, name).ok_or_else(|| format!("unknown user: {name}").into())
}

pub fn group_id(name: &str) -> Result<u32, Box<dyn Error>> {
    if let Ok(id) = name.parse() {
        return Ok(id);
    }

    let group = fs::read_to_string("/etc/group")?;
    parse_group_id(&group, name).ok_or_else(|| format!("unknown group: {name}").into())
}

fn parse_user_id(passwd: &str, name: &str) -> Option<u32> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next()? != name {
            return None;
        }
        fields.next()?;
        fields.next()?.parse().ok()
    })
}

fn parse_group_id(group: &str, name: &str) -> Option<u32> {
    group.lines().find_map(|line| {
        let mut fields = line.split(':');
        if fields.next()? != name {
            return None;
        }
        fields.next()?;
        fields.next()?.parse().ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_user_ids_by_name() {
        let passwd = "\
root:x:0:0:root:/root:/bin/bash
alice:x:1000:1000:Alice:/home/alice:/bin/sh
";

        assert_eq!(parse_user_id(passwd, "root"), Some(0));
        assert_eq!(parse_user_id(passwd, "alice"), Some(1000));
        assert_eq!(parse_user_id(passwd, "bob"), None);
    }

    #[test]
    fn reads_group_ids_by_name() {
        let group = "\
root:x:0:
wheel:x:998:alice
";

        assert_eq!(parse_group_id(group, "root"), Some(0));
        assert_eq!(parse_group_id(group, "wheel"), Some(998));
        assert_eq!(parse_group_id(group, "audio"), None);
    }

    #[test]
    fn accepts_numeric_ids_without_looking_them_up() {
        assert_eq!(user_id("4242").unwrap(), 4242);
        assert_eq!(group_id("4242").unwrap(), 4242);
    }
}
