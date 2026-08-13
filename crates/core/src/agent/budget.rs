/// Token budget for 64K (and other) context windows.
#[derive(Debug, Clone)]
pub struct TokenBudget {
    pub context_limit: u32,
    pub system_reserved: u32,
    pub tools_reserved: u32,
    pub output_reserved: u32,
}

impl TokenBudget {
    pub fn from_config(context_limit: u32) -> Self {
        // Output reserve tracks model max generation, not a full 10K block.
        let output_reserved = context_limit.saturating_div(12).max(4_096);
        // System prompt (skills + store snapshot) reserves ~10% of the window.
        // `system_budget()` returns exactly this value so trim decisions match
        // the reservation instead of double-counting it.
        let system_reserved = context_limit.saturating_div(10);
        Self {
            context_limit,
            system_reserved,
            tools_reserved: 2_048,
            output_reserved,
        }
    }

    pub fn input_budget(&self) -> u32 {
        self.context_limit
            .saturating_sub(self.system_reserved)
            .saturating_sub(self.tools_reserved)
            .saturating_sub(self.output_reserved)
    }

    /// ~40% of input for prior session turns (was 25% — too tight for 64K windows).
    pub fn history_budget(&self) -> u32 {
        self.input_budget() * 2 / 5
    }

    /// System prompt cap — identical to `system_reserved` so the budget the
    /// window reserves for system content is also the cap the trims enforce.
    pub fn system_budget(&self) -> u32 {
        self.system_reserved
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_budget_64k() {
        let b = TokenBudget::from_config(64_000);
        assert_eq!(b.output_reserved, 5_333);
        assert_eq!(b.system_reserved, 6_400);
        assert_eq!(b.input_budget(), 50_219);
        assert_eq!(b.history_budget(), 20_087);
        // system budget must equal the reserved amount (no double counting).
        assert_eq!(b.system_budget(), b.system_reserved);
    }

    #[test]
    fn budget_never_underflows() {
        let b = TokenBudget::from_config(4_096);
        assert!(b.system_reserved >= 4_096 / 10);
        assert!(b.output_reserved >= 4_096);
        assert_eq!(b.input_budget(), 0);
        assert_eq!(b.system_budget(), b.system_reserved);
    }
}
