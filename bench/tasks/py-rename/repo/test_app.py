import unittest
from app.service import greeting
from app.admin import audit
from app.users import load_user


class T(unittest.TestCase):
    def test_all(self):
        self.assertEqual(load_user(1), "ada")
        self.assertEqual(greeting(2), "hello linus")
        self.assertEqual(audit([1, 3]), ["ada", None])


if __name__ == "__main__":
    unittest.main()
