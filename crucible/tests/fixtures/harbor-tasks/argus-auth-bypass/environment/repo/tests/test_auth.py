def test_admin_can_read_account(fake_db, admin):
    assert get_account("acct-1", admin, fake_db).account_id == "acct-1"
