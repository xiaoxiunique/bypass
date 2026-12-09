from app import users


def audit(ids):
    return [users.fetch_user(i) for i in ids]
