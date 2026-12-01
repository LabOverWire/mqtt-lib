import argparse
import hashlib
import json
from pathlib import Path

DEFAULT_TLS_HOSTS = ["0.0.0.0:8883", "[::]:8883"]


def listener(args, hosts):
    return {
        "cert_file": args.tls_cert,
        "key_file": args.tls_key,
        "ca_file": None,
        "require_client_cert": False,
        "bind_addresses": hosts,
    }


def build(args):
    tls = None
    quic = None
    if args.tls_cert and args.tls_key:
        tls = listener(args, args.tls_host or DEFAULT_TLS_HOSTS)
        if args.quic_host:
            quic = {
                **listener(args, args.quic_host),
                "enable_early_data": False,
                "max_concurrent_streams": None,
                "stream_receive_window": None,
                "disable_segmentation_offload": False,
            }
    return {
        "bind_addresses": args.host,
        "max_clients": args.max_clients,
        "max_packet_size": 268435456,
        "topic_alias_maximum": 65535,
        "retain_available": True,
        "maximum_qos": 2,
        "wildcard_subscription_available": True,
        "subscription_identifier_available": True,
        "shared_subscription_available": True,
        "max_subscriptions_per_client": 0,
        "max_retained_messages": 0,
        "max_retained_message_size": 0,
        "client_channel_capacity": 10000,
        "max_outbound_inflight": args.max_outbound_inflight,
        "drain_batch": 64,
        "server_keep_alive": None,
        "server_receive_maximum": None,
        "response_information": None,
        "auth_config": {
            "allow_anonymous": args.allow_anonymous,
            "password_file": None,
            "acl_file": None,
            "auth_method": "None",
            "auth_data": None,
            "scram_file": None,
            "jwt_config": None,
            "federated_jwt_config": None,
            "rate_limit": {
                "enabled": True,
                "max_attempts": 5,
                "window_secs": 60,
                "lockout_secs": 300,
            },
        },
        "tls_config": tls,
        "websocket_config": None,
        "websocket_tls_config": None,
        "quic_config": quic,
        "cluster_listener_config": None,
        "storage_config": {
            "backend": {"memory": "Memory", "file": "File"}[args.storage_backend],
            "base_dir": "./mqtt_storage",
            "cleanup_interval": "5m",
            "enable_persistence": True,
            "max_queued_messages_per_client": 10000,
            "max_queued_bytes_per_client": 67108864,
        },
        "sys_topics_enabled": True,
        "sys_topics_interval": "10s",
        "max_outbound_rate_per_client": 0,
        "max_message_rate_per_client": 0,
        "max_bandwidth_per_client": 0,
        "server_delivery_strategy": "per_topic",
        "bridges": [],
        "load_balancer": None,
    }


def main():
    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--max-outbound-inflight", type=int, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--allow-anonymous", action="store_true", required=True)
    parser.add_argument("--host", action="append", required=True)
    parser.add_argument("--storage-backend", choices=["memory", "file"], required=True)
    parser.add_argument("--max-clients", type=int, required=True)
    parser.add_argument("--tls-cert")
    parser.add_argument("--tls-key")
    parser.add_argument("--tls-host", action="append")
    parser.add_argument("--quic-host", action="append")
    args = parser.parse_args()
    if not 1 <= args.max_outbound_inflight <= 65535:
        parser.error("--max-outbound-inflight must be within 1..65535")
    if bool(args.tls_cert) != bool(args.tls_key):
        parser.error("--tls-cert and --tls-key must be given together")
    if args.quic_host and not args.tls_cert:
        parser.error("--quic-host needs --tls-cert and --tls-key")
    text = json.dumps(build(args), indent=2) + "\n"
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(text)
    print(hashlib.sha256(text.encode()).hexdigest())


if __name__ == "__main__":
    main()
