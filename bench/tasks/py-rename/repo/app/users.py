_DB = {1: "ada", 2: "linus"}


def fetch_user(user_id):
    return _DB.get(user_id)
