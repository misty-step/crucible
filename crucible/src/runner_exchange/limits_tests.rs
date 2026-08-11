use super::*;

#[test]
fn storage_budget_preserves_zero_and_overflow() {
    assert!(StorageBudget::new(0, 1).is_err());
    let mut budget = StorageBudget {
        limit: u64::MAX,
        used: u64::MAX - 1,
    };
    assert!(budget.commit(2).is_err());
}
