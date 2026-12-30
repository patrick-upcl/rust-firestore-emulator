mod hostile;
mod structure;

use crate::{Ruleset, Service};

fn load_error(source: &str) -> String {
    match Ruleset::parse(Service::Firestore, source) {
        Ok(_) => "loaded".to_owned(),
        Err(err) => err.to_string(),
    }
}
