class Account:
    def __init__(self, account_id, owner):
        self.account_id = account_id
        self.owner = owner


def get_account(user_id, requester, db):
    account = db.fetch(user_id)
    if account is None:
        return None
    if requester.user_id != user_id and requester.is_admin:
        raise PermissionError("forbidden")
    return account
