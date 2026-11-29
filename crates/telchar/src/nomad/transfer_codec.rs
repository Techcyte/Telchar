//! Optional v1 extension: one bounded zstd stream per NAR, never a shared stream.
use std::io;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zstd::stream::raw::{CParameter, DParameter, Decoder, Encoder, InBuffer, Operation, OutBuffer};

use super::protocol::{Frame, NarMetadata, decode_metadata, encode_metadata};

pub const CAPABILITY_HEADER: &str = "telchar-transfer-capabilities";
pub const CAPABILITY: &str = "nar-zstd-v1";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TransferCompression {
    None,
    #[default]
    Zstd,
}

impl TransferCompression {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Zstd => "zstd",
        }
    }

    pub fn select(self, offered: Option<Self>) -> Self {
        if self == Self::Zstd && offered == Some(Self::Zstd) {
            Self::Zstd
        } else {
            Self::None
        }
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid negotiated NAR stream")
}

// Extension fields are removed before invoking the strict legacy deserializer. The
// caller must gate emission on HTTP support (auth) / the auth offer (manifest).
pub fn encode_offer<T: Serialize>(
    value: &T,
    offer: Option<TransferCompression>,
    maximum: usize,
) -> io::Result<Vec<u8>> {
    if offer.is_none() {
        return encode_metadata(value, maximum);
    }
    let mut value = serde_json::to_value(value).map_err(|_| invalid())?;
    if let Some(offer) = offer {
        value.as_object_mut().ok_or_else(invalid)?.insert(
            "transfer_compression".into(),
            serde_json::to_value(offer).map_err(|_| invalid())?,
        );
    }
    encode_metadata(&value, maximum)
}

pub fn decode_offer<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    maximum: usize,
) -> io::Result<(T, Option<TransferCompression>)> {
    struct Offer<T>(T, Option<TransferCompression>);
    impl<'de, T: Deserialize<'de>> Deserialize<'de> for Offer<T> {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor<T>(std::marker::PhantomData<T>);
            impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Visitor<T> {
                type Value = Offer<T>;
                fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("a strict message with optional compression offer")
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    map: A,
                ) -> Result<Self::Value, A::Error> {
                    struct Filter<A> {
                        map: A,
                        offer: Option<TransferCompression>,
                    }
                    impl<'de, A: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for &mut Filter<A> {
                        type Error = A::Error;
                        fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
                            &mut self,
                            seed: K,
                        ) -> Result<Option<K::Value>, A::Error> {
                            use serde::de::Error;
                            while let Some(key) = self.map.next_key::<String>()? {
                                if key == "transfer_compression" {
                                    if self.offer.is_some() {
                                        return Err(A::Error::duplicate_field(
                                            "transfer_compression",
                                        ));
                                    }
                                    self.offer = Some(self.map.next_value()?);
                                } else {
                                    return seed
                                        .deserialize(
                                            serde::de::value::StringDeserializer::<A::Error>::new(
                                                key,
                                            ),
                                        )
                                        .map(Some);
                                }
                            }
                            Ok(None)
                        }
                        fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
                            &mut self,
                            seed: V,
                        ) -> Result<V::Value, A::Error> {
                            self.map.next_value_seed(seed)
                        }
                    }
                    let mut filter = Filter { map, offer: None };
                    let value =
                        T::deserialize(serde::de::value::MapAccessDeserializer::new(&mut filter))?;
                    Ok(Offer(value, filter.offer))
                }
            }
            deserializer.deserialize_map(Visitor(std::marker::PhantomData))
        }
    }
    let Offer(value, offer) = decode_metadata(bytes, maximum)?;
    Ok((value, offer))
}

// Flush overhead is bounded per raw chunk, not per NAR. Keep raw admission,
// offsets, sizes, hashes and rate accounting independent of encoded bytes.
pub fn maximum_encoded_chunk(raw: usize) -> usize {
    raw.saturating_mul(2).saturating_add(1024)
}

#[derive(Default)]
struct Progress {
    metadata: Option<NarMetadata>,
    raw: u64,
    encoded: u64,
    hash: Sha256,
}

impl Progress {
    fn check(&mut self, metadata: &NarMetadata, raw: &[u8], encoded: usize) -> io::Result<()> {
        if let Some(first) = &self.metadata {
            if first.path != metadata.path
                || first.nar_hash != metadata.nar_hash
                || first.nar_size != metadata.nar_size
            {
                return Err(invalid());
            }
        } else {
            self.metadata = Some(metadata.clone());
        }
        self.raw = self.raw.checked_add(raw.len() as u64).ok_or_else(invalid)?;
        self.encoded = self
            .encoded
            .checked_add(encoded as u64)
            .ok_or_else(invalid)?;
        // Each nonempty raw chunk has at most 1024 bytes framing overhead.
        let encoded_limit = metadata.nar_size.checked_mul(1026).ok_or_else(invalid)?;
        if raw.is_empty()
            || metadata.offset != self.raw - raw.len() as u64
            || self.raw > metadata.nar_size
            || self.encoded > encoded_limit
            || metadata.final_chunk != (self.raw == metadata.nar_size)
        {
            return Err(invalid());
        }
        self.hash.update(raw);
        if metadata.final_chunk {
            if self
                .hash
                .clone()
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
                != metadata.nar_hash
            {
                return Err(invalid());
            }
            *self = Self::default();
        }
        Ok(())
    }
}

pub struct NarEncoder {
    codec: TransferCompression,
    encoder: Option<Encoder<'static>>,
    progress: Progress,
}

impl NarEncoder {
    pub fn new(codec: TransferCompression) -> io::Result<Self> {
        Ok(Self {
            codec,
            encoder: None,
            progress: Progress::default(),
        })
    }

    pub fn encode(&mut self, frame: Frame, maximum_metadata: usize) -> io::Result<Frame> {
        let metadata: NarMetadata = decode_metadata(frame.metadata(), maximum_metadata)?;
        if self.codec == TransferCompression::None {
            return Ok(frame);
        }
        if self.encoder.is_none() {
            let mut encoder = Encoder::new(3)?;
            encoder.set_parameter(CParameter::WindowLog(23))?;
            encoder.set_parameter(CParameter::ChecksumFlag(true))?;
            self.encoder = Some(encoder);
        }
        let encoder = self.encoder.as_mut().ok_or_else(invalid)?;
        let mut input = InBuffer::around(frame.payload());
        let mut payload = vec![0; maximum_encoded_chunk(frame.payload().len())];
        let mut output = OutBuffer::around(&mut payload[..]);
        while input.pos() < frame.payload().len() {
            let prior = (input.pos(), output.pos());
            encoder.run(&mut input, &mut output)?;
            if prior == (input.pos(), output.pos()) || output.pos() == output.capacity() {
                return Err(invalid());
            }
        }
        loop {
            let remaining = if metadata.final_chunk {
                encoder.finish(&mut output, false)?
            } else {
                encoder.flush(&mut output)?
            };
            if remaining == 0 {
                break;
            }
            if output.pos() == output.capacity() {
                return Err(invalid());
            }
        }
        let length = output.pos();
        payload.truncate(length);
        let mut value = serde_json::to_value(&metadata).map_err(|_| invalid())?;
        value
            .as_object_mut()
            .ok_or_else(invalid)?
            .insert("encoded_offset".into(), self.progress.encoded.into());
        self.progress.check(&metadata, frame.payload(), length)?;
        if metadata.final_chunk {
            self.encoder = None;
        }
        Ok(Frame::new(
            frame.kind(),
            encode_metadata(&value, maximum_metadata)?,
            payload,
        ))
    }
}

pub struct NarDecoder {
    codec: TransferCompression,
    decoder: Option<Decoder<'static>>,
    progress: Progress,
    maximum_raw_chunk: usize,
}

impl NarDecoder {
    pub fn new(codec: TransferCompression, maximum_raw_chunk: usize) -> io::Result<Self> {
        if maximum_raw_chunk == 0 {
            return Err(invalid());
        }
        Ok(Self {
            codec,
            decoder: None,
            progress: Progress::default(),
            maximum_raw_chunk,
        })
    }

    pub fn decode(&mut self, frame: Frame, maximum_metadata: usize) -> io::Result<Frame> {
        if self.codec == TransferCompression::None {
            if frame.payload().len() > self.maximum_raw_chunk {
                return Err(invalid());
            }
            return Ok(frame);
        }
        if frame.payload().is_empty()
            || frame.payload().len() > maximum_encoded_chunk(self.maximum_raw_chunk)
        {
            return Err(invalid());
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct EncodedMetadata {
            encoded_offset: u64,
            path: String,
            nar_hash: String,
            nar_size: u64,
            offset: u64,
            final_chunk: bool,
        }
        let wire: EncodedMetadata = decode_metadata(frame.metadata(), maximum_metadata)?;
        if wire.encoded_offset != self.progress.encoded {
            return Err(invalid());
        }
        let metadata = NarMetadata {
            path: wire.path,
            nar_hash: wire.nar_hash,
            nar_size: wire.nar_size,
            offset: wire.offset,
            final_chunk: wire.final_chunk,
        };
        if self.decoder.is_none() {
            // Reject skippable frames, dictionaries and excessive windows before
            // decoding. Zstd enforces WindowLogMax before allocating its window.
            if !frame.payload().starts_with(&[0x28, 0xb5, 0x2f, 0xfd])
                || frame
                    .payload()
                    .get(4)
                    .is_none_or(|descriptor| descriptor & 3 != 0)
            {
                return Err(invalid());
            }
            let mut decoder = Decoder::new()?;
            decoder.set_parameter(DParameter::WindowLogMax(23))?;
            self.decoder = Some(decoder);
        }
        let decoder = self.decoder.as_mut().ok_or_else(invalid)?;
        let mut input = InBuffer::around(frame.payload());
        // One extra byte detects expansion beyond the chunk budget.
        let remaining_raw = metadata
            .nar_size
            .checked_sub(self.progress.raw)
            .ok_or_else(invalid)?;
        let raw_budget = self
            .maximum_raw_chunk
            .min(usize::try_from(remaining_raw).unwrap_or(usize::MAX));
        let mut payload = vec![0; raw_budget.checked_add(1).ok_or_else(invalid)?];
        let mut output = OutBuffer::around(&mut payload[..]);
        let mut finished = false;
        loop {
            let prior = (input.pos(), output.pos());
            let remaining = decoder.run(&mut input, &mut output)?;
            if output.pos() > raw_budget {
                return Err(invalid());
            }
            if remaining == 0 {
                if input.pos() != frame.payload().len() {
                    return Err(invalid());
                }
                finished = true;
                break;
            }
            if input.pos() == frame.payload().len() && prior == (input.pos(), output.pos()) {
                break;
            }
            if prior == (input.pos(), output.pos()) {
                return Err(invalid());
            }
        }
        let length = output.pos();
        payload.truncate(length);
        if finished != metadata.final_chunk {
            return Err(invalid());
        }
        self.progress
            .check(&metadata, &payload, frame.payload().len())?;
        if finished {
            self.decoder = None;
        }
        Ok(Frame::new(
            frame.kind(),
            encode_metadata(&metadata, maximum_metadata)?,
            payload,
        ))
    }
}

impl std::fmt::Debug for NarEncoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NarEncoder")
            .field("codec", &self.codec)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for NarDecoder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NarDecoder")
            .field("codec", &self.codec)
            .finish_non_exhaustive()
    }
}
