def normalize_spaces(text):
    return " ".join(text.split())


def title_case(text):
    return text.title()


def format_title(text):
    return title_case(normalize_spaces(text))
