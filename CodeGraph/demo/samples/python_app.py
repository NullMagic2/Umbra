from python_helpers import normalize

RUN_LIMIT = 5


class Processor:
    enabled = True

    def process(self, value):
        normalized = normalize(value)
        result = normalized + RUN_LIMIT
        return result


def run(value):
    processor = Processor()
    output = processor.process(value)
    return output
