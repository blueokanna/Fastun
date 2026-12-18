//! Readers as streams of packets and writers as sinks of packets.

use std::io;
use std::marker::PhantomData;
use std::ops::Range;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::BytesMut;
use futures_core::Stream;
use futures_sink::Sink;

use crate::Packet;
use crate::io::{Reader, Writer};
use crate::layer::{Ip, Layer};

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
        if this.block.len() < PACKET {
            this.block = BytesMut::zeroed(BLOCK);
        }
        let length = match ready!(this.reader.poll_recv_packet(cx, &mut this.block)) {
            Ok(length) => length,
            Err(error) => return Poll::Ready(Some(Err(error))),
        };
        Poll::Ready(Some(Ok(this.block.split_to(length))))
    }
}

/// A sink for ordinary packets with unverified checksums. Staging follows the writer's batch
/// limits and accepts a maximum of 64 packets, each up to 65,664 bytes or the device's limit.
pub struct PacketSink<B, L: Layer = Ip> {
    writer: Writer<L>,
    bytes: Vec<u8>,
    packets: Vec<Range<usize>>,
    item: PhantomData<fn(B)>,
}

impl<B, L: Layer> Unpin for PacketSink<B, L> {}

impl<B: AsRef<[u8]>, L: Layer> PacketSink<B, L> {
    /// A sink that writes with `writer`.
    pub fn new(writer: Writer<L>) -> PacketSink<B, L> {
        PacketSink {
            writer,
            bytes: Vec::new(),
            packets: Vec::new(),
            item: PhantomData,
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

    /// The writer back. Packets gathered and not flushed are lost.
    pub fn into_inner(self) -> Writer<L> {
        self.writer
    }

    fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.writer.poll_writable(cx))?;
        if !self.packets.is_empty() {
            let mut packets = [Packet::new(&[]); BATCH];
            let batch = &mut packets[..self.packets.len()];
            for (packet, span) in batch.iter_mut().zip(&self.packets) {
                *packet = Packet::new(&self.bytes[span.clone()]);
            }
            let handed = self.writer.try_send(batch);
            self.packets.clear();
            self.bytes.clear();
            handed?;
        }
        self.writer.poll_writable(cx)
    }
}

impl<B: AsRef<[u8]>, L: Layer> Sink<B> for PacketSink<B, L> {
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let takes = this.writer.takes();
        let limits = this.writer.batch_limits();
        let prefix = takes.framing.prefix.len();
        let total = this.bytes.len().saturating_add(this.packets.len() * prefix);
        let next = takes
            .max_frame
            .min(PACKET)
            .saturating_add(prefix)
            .min(limits.max_wire_bytes);
        if !this.packets.is_empty()
            && (this.packets.len() >= limits.max_packets.min(limits.max_writes).min(BATCH)
                || next > limits.max_wire_bytes.saturating_sub(total))
        {
            ready!(this.poll_write(cx))?;
        }
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: B) -> io::Result<()> {
        let this = self.get_mut();
        let takes = this.writer.takes();
        let limits = this.writer.batch_limits();
        let bytes = item.as_ref();
        let count = this.packets.len() + 1;
        // Reject a malformed item before it can invalidate packets already staged.
        let encoded = takes.vectored(limits, &[bytes])?.wire_bytes();
        let staged = this.bytes.len() + this.packets.len() * takes.framing.prefix.len();
        if bytes.len() > PACKET
            || count > limits.max_packets.min(limits.max_writes).min(BATCH)
            || encoded > limits.max_wire_bytes.saturating_sub(staged)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "packet exceeds the sink's staging limit",
            ));
        }
        this.bytes
            .try_reserve(bytes.len())
            .map_err(io::Error::other)?;
        this.packets.try_reserve(1).map_err(io::Error::other)?;
        let start = this.bytes.len();
        this.bytes.extend_from_slice(bytes);
        this.packets.push(start..this.bytes.len());
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_write(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_write(cx)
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
    pub fn into_sink<B: AsRef<[u8]>>(self) -> PacketSink<B, L> {
        PacketSink::new(self)
    }
}
