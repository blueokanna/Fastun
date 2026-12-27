//! Readers as streams of packets and writers as sinks of packets.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::BytesMut;
use futures_core::Stream;
use futures_sink::Sink;

use crate::io::{Reader, Writer};
use crate::layer::{Ip, Layer};
use crate::{OwnedFrame, Packet};

/// Room kept ahead for one packet: the largest frame a reader holds, an IPv6 packet of 65,535
/// bytes of payload and its header behind an Ethernet header and VLAN tags, rounded up.
const PACKET: usize = 65_536 + 128;
const BLOCK: usize = 256 * 1024;
const BATCH: usize = 64;

/// A reader as a stream of packets. Each item is one packet, cut from its segment and with a
/// complete checksum, in a buffer of its own; the buffers are cut from larger blocks, so the
/// stream allocates once for many packets. An error is an item too, and the stream goes on.
pub struct PacketStream<L: Layer = Ip> {
    reader: Reader<L>,
    block: BytesMut,
}

impl<L: Layer> Unpin for PacketStream<L> {}

impl<L: Layer> PacketStream<L> {
    /// A stream that reads with `reader`.
    pub fn new(reader: Reader<L>) -> PacketStream<L> {
        PacketStream {
            reader,
            block: BytesMut::new(),
        }
    }

    /// The reader.
    pub fn get_ref(&self) -> &Reader<L> {
        &self.reader
    }

    /// The reader, for its settings.
    pub fn get_mut(&mut self) -> &mut Reader<L> {
        &mut self.reader
    }

    /// The reader back.
    pub fn into_inner(self) -> Reader<L> {
        self.reader
    }
}

impl<L: Layer> Stream for PacketStream<L> {
    type Item = io::Result<BytesMut>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<io::Result<BytesMut>>> {
        let this = self.get_mut();
        let needed = match ready!(this.reader.poll_packet_len(cx)) {
            Ok(length) => length,
            Err(error) => return Poll::Ready(Some(Err(error))),
        };
        this.block.clear();
        if this.block.capacity() < needed && !this.block.try_reclaim(needed) {
            this.block = BytesMut::with_capacity(BLOCK.max(needed));
        }
        this.block.resize(needed, 0);
        let length = match ready!(this.reader.poll_recv_packet(cx, &mut this.block)) {
            Ok(length) => length,
            Err(error) => return Poll::Ready(Some(Err(error))),
        };
        Poll::Ready(Some(Ok(this.block.split_to(length))))
    }
}

/// Provides the bytes and offload metadata of an item submitted to a [`PacketSink`].
pub trait AsPacket {
    /// The packet. Its bytes and metadata must stay stable while the item is staged.
    fn as_packet(&self) -> Packet<'_>;
}

impl AsPacket for Packet<'_> {
    fn as_packet(&self) -> Packet<'_> {
        *self
    }
}

impl AsPacket for OwnedFrame {
    fn as_packet(&self) -> Packet<'_> {
        self.packet()
    }
}

impl<T: AsPacket + ?Sized> AsPacket for &T {
    fn as_packet(&self) -> Packet<'_> {
        T::as_packet(self)
    }
}

impl<const N: usize> AsPacket for [u8; N] {
    fn as_packet(&self) -> Packet<'_> {
        Packet::new(self)
    }
}

macro_rules! byte_packets {
    ($($type:ty),+ $(,)?) => {$(
        impl AsPacket for $type {
            fn as_packet(&self) -> Packet<'_> {
                Packet::new(self.as_ref())
            }
        }
    )+};
}
byte_packets!([u8], Vec<u8>, Box<[u8]>, bytes::Bytes, BytesMut);

struct Staged<B> {
    item: B,
    writes: usize,
    wire_bytes: usize,
}

/// A sink that stages up to 64 packet items and preserves their checksum and GSO metadata.
#[must_use = "flush the sink before dropping staged packets"]
pub struct PacketSink<B, L: Layer = Ip> {
    writer: Writer<L>,
    packets: VecDeque<Staged<B>>,
    view: fn(&B) -> Packet<'_>,
}

impl<B, L: Layer> Unpin for PacketSink<B, L> {}

impl<B: AsPacket, L: Layer> PacketSink<B, L> {
    /// A sink that writes with `writer`.
    pub fn new(writer: Writer<L>) -> PacketSink<B, L> {
        Self::with_view(writer, B::as_packet)
    }
}

impl<B, L: Layer> PacketSink<B, L> {
    /// A sink that treats each item as an ordinary packet with an unverified checksum.
    pub fn from_bytes(writer: Writer<L>) -> Self
    where
        B: AsRef<[u8]>,
    {
        Self::with_view(writer, |item| Packet::new(item.as_ref()))
    }

    fn with_view(writer: Writer<L>, view: fn(&B) -> Packet<'_>) -> Self {
        PacketSink {
            writer,
            packets: VecDeque::new(),
            view,
        }
    }

    /// The writer.
    pub fn get_ref(&self) -> &Writer<L> {
        &self.writer
    }

    /// The writer, for its settings.
    pub fn get_mut(&mut self) -> &mut Writer<L> {
        &mut self.writer
    }

    /// Returns the writer and the staged items it has yet to accept, in their original order.
    pub fn into_parts(self) -> (Writer<L>, impl Iterator<Item = B>) {
        (
            self.writer,
            self.packets.into_iter().map(|packet| packet.item),
        )
    }

    fn batch_len(&self) -> usize {
        let limits = self.writer.batch_limits();
        let (mut writes, mut bytes) = (0usize, 0usize);
        let count = self
            .packets
            .iter()
            .take(limits.max_packets)
            .take_while(|packet| {
                writes = writes.saturating_add(packet.writes);
                bytes = bytes.saturating_add(packet.wire_bytes);
                writes <= limits.max_writes && bytes <= limits.max_wire_bytes
            })
            .count();
        // A caller can change the writer's limits after staging. Submit the first item alone
        // in that case so validation reports the new limit and leaves the item recoverable.
        count.max(1)
    }

    fn poll_submit(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.packets.is_empty() {
            let mut packets = [Packet::new(&[]); BATCH];
            let count = self.batch_len();
            let batch = &mut packets[..count];
            for (packet, staged) in batch.iter_mut().zip(&self.packets) {
                *packet = (self.view)(&staged.item);
            }
            let before = self.writer.stats().packets;
            let result = ready!(self.writer.poll_send(cx, batch));
            if result.is_ok() || self.writer.stats().packets != before {
                self.packets.drain(..count);
            }
            result?;
        }
        Poll::Ready(Ok(()))
    }
}

impl<B, L: Layer> Sink<B> for PacketSink<B, L> {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.packets.len() == BATCH || this.packets.len() > this.batch_len() {
            return this.poll_submit(cx);
        }
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: B) -> io::Result<()> {
        let this = self.get_mut();
        let packet = (this.view)(&item);
        if this.packets.len() == BATCH || packet.data.len() > PACKET {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "packet exceeds the sink's staging limit",
            ));
        }
        let (writes, wire_bytes) = this.writer.packet_cost(packet)?;
        this.packets.try_reserve(1).map_err(io::Error::other)?;
        this.packets.push_back(Staged {
            item,
            writes,
            wire_bytes,
        });
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_submit(cx))?;
        this.writer.poll_writable(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

impl<L: Layer> Reader<L> {
    /// The reader as a stream of packets.
    pub fn into_stream(self) -> PacketStream<L> {
        PacketStream::new(self)
    }
}

impl<L: Layer> Writer<L> {
    /// The writer as a sink of packets of type `B`.
    pub fn into_sink<B: AsPacket>(self) -> PacketSink<B, L> {
        PacketSink::new(self)
    }
}
