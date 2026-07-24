def test_processes_one_item(store, handle):
    assert process_next(store, handle) is True
