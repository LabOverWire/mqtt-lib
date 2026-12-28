#![cfg(feature = "broker")]
use bytes::{Bytes, BytesMut};
use mqtt5::broker::router::{
    DeliveryLanes, LaneReceivers, MessageRouter, SubscriptionRequest, TakeoverNotice,
};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::transport::packet_io::encode_packet_to_buffer;
use mqtt5::{Packet, QoS};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use tokio::sync::oneshot;

const SUBSCRIBERS: usize = 32;
const WARMUP_ROUNDS: usize = 64;
const MEASURED_ROUNDS: usize = 256;
const MAX_ALLOCATIONS_PER_DELIVERY: u64 = 4;
const TOPIC: &str = "fan/out/sensor";
const PUBLISHER: &str = "sensor-publisher";

struct ThreadCountingAllocator;

thread_local! {
    static THREAD_ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

fn count_allocation() {
    let _ = THREAD_ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
}

unsafe impl GlobalAlloc for ThreadCountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: ThreadCountingAllocator = ThreadCountingAllocator;

fn thread_allocations() -> u64 {
    THREAD_ALLOCATIONS.with(Cell::get)
}

struct FanOut {
    router: MessageRouter,
    receivers: Vec<LaneReceivers>,
    takeover_receivers: Vec<oneshot::Receiver<TakeoverNotice>>,
    write_buffer: BytesMut,
}

fn ingress_publish(qos: QoS) -> PublishPacket {
    let mut publish = PublishPacket::new(TOPIC, Bytes::from_static(&[7u8; 16]), qos);
    if qos != QoS::AtMostOnce {
        publish.packet_id = Some(11);
    }
    publish
        .properties
        .set_content_type("application/octet-stream".to_string());
    publish
        .properties
        .add_user_property("site".to_string(), "north".to_string());
    publish.properties.inject_sender(Some("sensor-user"));
    publish.properties.inject_client_id(Some(PUBLISHER));
    publish
}

async fn fan_out(qos: QoS) -> FanOut {
    let router = MessageRouter::new();
    let mut receivers = Vec::with_capacity(SUBSCRIBERS);
    let mut takeover_receivers = Vec::with_capacity(SUBSCRIBERS);
    for index in 0..SUBSCRIBERS {
        let client_id = format!("subscriber-{index}");
        let (lanes, lane_receivers) = DeliveryLanes::channel(1024);
        let (takeover_tx, takeover_rx) = oneshot::channel();
        router
            .register_client(
                client_id.clone(),
                lanes,
                router.queue_handle(&client_id),
                takeover_tx,
            )
            .await;
        router
            .subscribe(SubscriptionRequest::new(&client_id, "fan/out/+", qos))
            .await
            .expect("subscribe");
        receivers.push(lane_receivers);
        takeover_receivers.push(takeover_rx);
    }
    FanOut {
        router,
        receivers,
        takeover_receivers,
        write_buffer: BytesMut::with_capacity(4096),
    }
}

impl FanOut {
    async fn deliver_round(&mut self, publish: &PublishPacket) -> u64 {
        self.router.route_message(publish, Some(PUBLISHER)).await;
        let mut delivered = 0;
        for receiver in &mut self.receivers {
            while let Ok(routable) = receiver.try_recv() {
                let mut outbound = routable.restamped().publish;
                outbound.protocol_version = 5;
                if outbound.qos != QoS::AtMostOnce {
                    outbound.packet_id = Some(1);
                }
                self.write_buffer.clear();
                encode_packet_to_buffer(&Packet::Publish(outbound), &mut self.write_buffer)
                    .expect("encode");
                delivered += 1;
            }
        }
        delivered
    }
}

async fn assert_fan_out_allocations(qos: QoS) {
    let mut fan_out = fan_out(qos).await;
    let publish = ingress_publish(qos);
    for _ in 0..WARMUP_ROUNDS {
        fan_out.deliver_round(&publish).await;
    }
    let before = thread_allocations();
    let mut delivered = 0;
    for _ in 0..MEASURED_ROUNDS {
        delivered += fan_out.deliver_round(&publish).await;
    }
    let allocations = thread_allocations() - before;
    assert_eq!(fan_out.takeover_receivers.len(), SUBSCRIBERS);
    assert_eq!(delivered, (SUBSCRIBERS * MEASURED_ROUNDS) as u64);
    assert!(
        allocations <= delivered * MAX_ALLOCATIONS_PER_DELIVERY,
        "{qos:?} fan-out made {allocations} allocations for {delivered} deliveries"
    );
}

#[tokio::test]
async fn qos0_fan_out_does_not_copy_the_publish_per_subscriber() {
    assert_fan_out_allocations(QoS::AtMostOnce).await;
}

#[tokio::test]
async fn qos1_fan_out_does_not_copy_the_publish_per_subscriber() {
    assert_fan_out_allocations(QoS::AtLeastOnce).await;
}
