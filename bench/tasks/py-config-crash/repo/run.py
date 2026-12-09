import sys
import config

cfg = config.load(sys.argv[1] if len(sys.argv) > 1 else "settings.json")
print(f"listening on {cfg['host']}:{cfg['port']} debug={cfg['debug']}")
