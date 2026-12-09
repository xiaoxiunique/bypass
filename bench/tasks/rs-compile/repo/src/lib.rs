use std::collections::HashMap;

pub struct Inventory {
    items: HashMap<String, u32>,
}

impl Inventory {
    pub fn new() -> Self {
        Inventory { items: HashMap::new() }
    }

    pub fn add(&mut self, name: &str, qty: u32) {
        *self.items.entry(name).or_insert(0) += qty;
    }

    pub fn take(&mut self, name: &str, qty: u32) -> Result<u32, String> {
        let have = self.items.get_mut(name).ok_or(format!("no {name}"))?;
        if *have < qty {
            return Err(format!("only {have} {name}"));
        }
        *have -= qty;
        have
    }

    pub fn total(&self) -> u32 {
        self.items.values().sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_take() {
        let mut inv = Inventory::new();
        inv.add("bolt", 5);
        inv.add("bolt", 2);
        assert_eq!(inv.take("bolt", 3), Ok(4));
        assert!(inv.take("nut", 1).is_err());
        assert_eq!(inv.total(), 4);
    }
}
