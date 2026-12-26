//! Commands that create definitions.
use std::fs;
use std::path::PathBuf;

use finestatemachine::console::{copy, make_machine};
use finestatemachine::definition::Registry;
use uuid::Uuid;

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn machines_can_be_created_and_copied_but_never_overwritten() {
    let dir = Dir(std::env::temp_dir().join(format!("fsm-{}", Uuid::new_v4())));
    fs::create_dir(&dir.0).unwrap();
    fs::copy("machines/ticket.yaml", dir.0.join("ticket.yaml")).unwrap();
    let load = || Registry::load_dir(&dir.0).unwrap();

    make_machine(&load(), &dir.0, "invoice").unwrap();
    let path = copy(&load(), &dir.0, "ticket", "incident").unwrap();
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains("machine: incident\n") && text.contains("# Checked by"));
    let registry = load();
    assert_eq!(registry.iter().count(), 3);
    assert_eq!(registry.get("incident").unwrap().tests.len(), 3);

    let before = fs::read_to_string(dir.0.join("ticket.yaml")).unwrap();
    assert!(make_machine(&registry, &dir.0, "ticket").is_err());
    assert!(copy(&registry, &dir.0, "invoice", "ticket").is_err());
    assert!(copy(&registry, &dir.0, "nothing", "other").is_err());
    assert!(make_machine(&registry, &dir.0, "../escape").is_err());
    fs::write(dir.0.join("taken.yaml"), "").ok();
    assert!(make_machine(&registry, &dir.0, "taken").is_err());
    assert_eq!(
        fs::read_to_string(dir.0.join("ticket.yaml")).unwrap(),
        before
    );
}
