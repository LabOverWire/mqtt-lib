PAYLOAD_BYTES = 256
TOPIC_BYTES = len("bench/test/0")
FIXED_HEADER_BYTES = 3
TOPIC_LENGTH_BYTES = 2
PROPERTY_LENGTH_BYTES = 1
BYTES_PER_MESSAGE = (
    FIXED_HEADER_BYTES
    + TOPIC_LENGTH_BYTES
    + TOPIC_BYTES
    + PROPERTY_LENGTH_BYTES
    + PAYLOAD_BYTES
)
DEFAULT_WINDOW = 262_144
DEFAULT_STREAM_LIMIT = 100
CONNECTION_WINDOW = 1_048_576
COINCIDENCE_TOLERANCE = 0.01

STREAM_CREDIT = "stream credit"
STREAM_WINDOW = "stream window"
CONNECTION = "connection window"
COINCIDING = "stream and connection window"
BINDING_LIMITS = (STREAM_CREDIT, STREAM_WINDOW, CONNECTION, COINCIDING)


def stream_bound(strategy, topics, stream_limit, window, rtt):
    if strategy == "per-publish":
        return stream_limit / rtt
    streams = 1 if strategy == "control-only" else topics
    return streams * window / rtt / BYTES_PER_MESSAGE


def connection_bound(rtt):
    return CONNECTION_WINDOW / rtt / BYTES_PER_MESSAGE


def predicted_rate(stream, connection):
    return min(stream, connection)


def binding_limit(strategy, stream, connection):
    stream_label = STREAM_CREDIT if strategy == "per-publish" else STREAM_WINDOW
    if abs(stream - connection) <= COINCIDENCE_TOLERANCE * connection:
        return COINCIDING if stream_label == STREAM_WINDOW else stream_label
    return stream_label if stream < connection else CONNECTION
