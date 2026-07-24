def test_format_title_collapses_space_and_capitalizes():
    assert format_title("  hello   world ") == "Hello World"
