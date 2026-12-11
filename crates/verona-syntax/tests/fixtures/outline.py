# Fixture with decorators, duplicate names and asynchronous functions.
class Reader:
    @classmethod
    async def read(cls):
        def decode(value):
            return "🍵" + value
        return decode("ready")

def read():
    return "standalone"
