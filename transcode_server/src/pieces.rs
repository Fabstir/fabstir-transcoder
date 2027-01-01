//! Films too large for one upload. S5.js encrypts such a film as usual, cuts the result
//! into pieces, and uploads a small encrypted list of them. The CID a job is given is
//! that of the list. Nothing here may log the list, because it holds the film's key.

use crate::encrypt_file::{chunk_nonce, CHUNK_SIZE, TAG_SIZE};
use crate::s5::download_onto;
use crate::shared;
use crate::transcode_video::duration_from_header;
use crate::utils::{bytes_to_base64url, content_parts, locations_url, retry_pause};
use crate::JobFailure;

use anyhow::anyhow;
use chacha20poly1305::{aead::Aead, KeyInit, XChaCha20Poly1305};
use futures::StreamExt;
use serde::Deserialize;
use std::fs::File;
use std::io::{Read, Write};

/// What every list starts with, whatever its version.
const MARK: &[u8] = b"S5.pro/pieces";
const FIRST_LINE: &[u8] = b"S5.pro/pieces1";

/// The largest piece S5.js can upload. A list is one upload too, so it's no longer.
const MAX_PIECE_SIZE: u64 = 33_554_432;
const MAX_LOCATIONS_SIZE: u64 = 1024 * 1024;

const ENCRYPTED_CHUNK: usize = CHUNK_SIZE + TAG_SIZE;

/// A failed piece costs the whole film, and a large film has thousands of them, so they
/// get more attempts than a file that is downloaded whole.
pub(crate) const PIECE_ATTEMPTS: u32 = 5;

/// A portal is slow to find a piece nobody has read lately. In the S5.js developer's
/// measurements, three at a time was about twice as fast as one.
const DEFAULT_PIECES_AT_ONCE: u64 = 3;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListJson {
    size: u64,
    encrypted_size: u64,
    padding: u64,
    key: String,
    pieces: Vec<PieceJson>,
    /// Any JSON value, so that an unusable one doesn't cost the film.
    #[serde(default)]
    duration: serde_json::Value,
}

#[derive(Deserialize)]
struct PieceJson {
    hash: String,
    size: u64,
}

#[derive(Clone, Copy)]
struct Piece {
    hash: blake3::Hash,
    size: u64,
}

/// Has no `Debug`, so that the key can't end up in a log by accident.
struct PieceList {
    size: u64,
    /// The length of the film in seconds, where the list says.
    duration: Option<f64>,
    key: [u8; 32],
    pieces: Vec<Piece>,
}

/// The list in a decrypted file, or `None` if the file is a film.
fn read_list(path: &str) -> std::io::Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(MARK.len() as u64)
        .read_to_end(&mut bytes)?;
    if bytes != MARK {
        return Ok(None);
    }
    // Anything longer than a list can be gets cut off here, and then isn't valid.
    file.take(MAX_PIECE_SIZE).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Reads a list and checks everything that can be checked before downloading.
fn parse_list(file: &[u8]) -> Result<PieceList, JobFailure> {
    let invalid = |problem: &str| {
        eprintln!("Invalid list of pieces: {}", problem);
        JobFailure::bad_input("Invalid list of pieces")
    };

    let line_end = file.iter().position(|b| *b == b'\n').unwrap_or(file.len());
    let (first_line, rest) = file.split_at(line_end);
    if first_line != FIRST_LINE {
        eprintln!("Unsupported version of the list of pieces");
        return Err(JobFailure::bad_input(
            "Unsupported version of the list of pieces",
        ));
    }
    // The padding of the encrypted file, which JSON can't contain.
    let end = rest.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    // Only the position of an error: its message can quote the key.
    let list: ListJson = serde_json::from_slice(&rest[..end])
        .map_err(|e| invalid(&format!("bad JSON at {}:{}", e.line(), e.column())))?;

    let key = parse_hex(&list.key).ok_or_else(|| invalid("the key isn't 32 bytes in hex"))?;
    let mut pieces = Vec::with_capacity(list.pieces.len());
    let mut total: u64 = 0;
    for (index, piece) in list.pieces.iter().enumerate() {
        if piece.size == 0 || piece.size > MAX_PIECE_SIZE {
            return Err(invalid("the size of a piece is out of range"));
        }
        let is_last = index + 1 == list.pieces.len();
        if !is_last && piece.size % ENCRYPTED_CHUNK as u64 != 0 {
            return Err(invalid("a piece isn't cut between chunks"));
        }
        let hash = parse_hex(&piece.hash).ok_or_else(|| invalid("a hash isn't 32 bytes in hex"))?;
        // Can't overflow: that would take 2^39 pieces.
        total += piece.size;
        pieces.push(Piece {
            hash: hash.into(),
            size: piece.size,
        });
    }

    let expected = list
        .size
        .checked_add(list.padding)
        .and_then(encrypted_size_of);
    if list.size == 0 || total != list.encrypted_size || Some(total) != expected {
        return Err(invalid("the sizes don't add up"));
    }

    Ok(PieceList {
        size: list.size,
        duration: list
            .duration
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0),
        key,
        pieces,
    })
}

fn parse_hex(text: &str) -> Option<[u8; 32]> {
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(text, &mut bytes).ok()?;
    Some(bytes)
}

/// The size of `content` bytes once every chunk of them has its tag.
fn encrypted_size_of(content: u64) -> Option<u64> {
    let chunk = CHUNK_SIZE as u64;
    let chunks = content / chunk + u64::from(content % chunk != 0);
    content.checked_add(chunks * TAG_SIZE as u64)
}

/// Decrypts pieces in order onto the end of a file.
struct FilmWriter {
    file: File,
    cipher: XChaCha20Poly1305,
    /// Runs on from one piece to the next, because it's the nonce.
    next_chunk: u64,
    /// How much of the film is still to come. Whatever follows it is padding.
    remaining: u64,
}

impl FilmWriter {
    fn new(file: File, list: &PieceList) -> Self {
        FilmWriter {
            file,
            cipher: XChaCha20Poly1305::new(&list.key.into()),
            next_chunk: 0,
            remaining: list.size,
        }
    }

    fn add(&mut self, piece: &[u8]) -> Result<(), JobFailure> {
        for chunk in piece.chunks(ENCRYPTED_CHUNK) {
            let content = self
                .cipher
                .decrypt(&chunk_nonce(self.next_chunk), chunk)
                .map_err(|e| {
                    eprintln!("Decryption error in chunk {}: {}", self.next_chunk, e);
                    JobFailure::server("Source decryption failed")
                })?;
            self.next_chunk += 1;

            let wanted = self.remaining.min(content.len() as u64);
            self.file
                .write_all(&content[..wanted as usize])
                .map_err(|e| {
                    eprintln!("Failed to write a film in pieces: {}", e);
                    if rustix::io::Errno::from_io_error(&e) == Some(rustix::io::Errno::NOSPC) {
                        JobFailure::no_room()
                    } else {
                        JobFailure::server("Source could not be stored")
                    }
                })?;
            self.remaining -= wanted;
        }
        Ok(())
    }
}

/// Bytes this process can still write to the disk that `path` is on.
pub(crate) fn free_space(path: &str) -> Option<u64> {
    let disk = rustix::fs::statvfs(path).ok()?;
    disk.f_bavail.checked_mul(disk.f_frsize)
}

/// Takes the space for a film before any of it is there, so that films downloading side by
/// side can't each count on the same free space, and run out of it after hours. The file's
/// length stays as it is. A disk that can't do this is no reason to refuse.
fn reserve(film: &File, size: u64) -> Result<(), JobFailure> {
    use rustix::{fs::FallocateFlags, io::Errno};
    match rustix::fs::fallocate(film, FallocateFlags::KEEP_SIZE, 0, size) {
        Err(Errno::NOSPC) => {
            eprintln!("No room to reserve {} bytes for the film", size);
            Err(JobFailure::no_room())
        }
        Err(e) => {
            eprintln!("Could not reserve space for the film: {}", e);
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// One attempt at a piece, kept in memory: writing it out as well would need twice the
/// disk traffic of the film.
fn download_piece(portal_url: &str, piece: &Piece) -> anyhow::Result<Vec<u8>> {
    let blob_hash = [&[0x1f], piece.hash.as_bytes().as_slice()].concat();
    let url = locations_url(portal_url, &bytes_to_base64url(&blob_hash));
    let mut locations = Vec::new();
    download_onto(&mut locations, &url, MAX_LOCATIONS_SIZE)?;

    let mut bytes = Vec::with_capacity(piece.size as usize);
    for part in content_parts(std::str::from_utf8(&locations)?)? {
        let missing = piece.size - bytes.len() as u64;
        download_onto(&mut bytes, &part, missing)?;
    }
    if bytes.len() as u64 != piece.size {
        return Err(anyhow!("{} of {} bytes", bytes.len(), piece.size));
    }
    if blake3::hash(&bytes) != piece.hash {
        return Err(anyhow!("its hash is wrong"));
    }
    Ok(bytes)
}

async fn fetch_piece(
    portal_url: String,
    piece: Piece,
    number: usize,
) -> Result<Vec<u8>, JobFailure> {
    for attempt in 1..=PIECE_ATTEMPTS {
        let portal_url = portal_url.clone();
        let problem =
            match tokio::task::spawn_blocking(move || download_piece(&portal_url, &piece)).await {
                Ok(Ok(bytes)) => return Ok(bytes),
                Ok(Err(e)) => e.to_string(),
                Err(e) => e.to_string(),
            };
        eprintln!(
            "Piece {} attempt {}/{} failed: {}",
            number, attempt, PIECE_ATTEMPTS, problem
        );
        if attempt < PIECE_ATTEMPTS {
            tokio::time::sleep(retry_pause(attempt)).await;
        }
    }
    Err(JobFailure::server("Source download failed"))
}

/// Each piece on its way takes up to 32 MiB of memory, in every running job.
fn pieces_at_once(setting: u64) -> usize {
    setting.clamp(1, 16) as usize
}

/// Runs file work off the async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, JobFailure> + Send + 'static,
) -> Result<T, JobFailure> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|e| {
        eprintln!("Storing a film in pieces failed: {}", e);
        Err(JobFailure::server("Source could not be stored"))
    })
}

/// If the decrypted file at `path` is a list of pieces, puts the film in its place. Any
/// other file is a film already, and stays as it is.
pub(crate) async fn replace_list_with_film(
    task_id: &str,
    portal_url: &str,
    path: &str,
) -> Result<(), JobFailure> {
    let list_path = path.to_string();
    let file = blocking(move || {
        read_list(&list_path).map_err(|e| {
            eprintln!("Failed to read a decrypted source: {}", e);
            JobFailure::server("Source could not be stored")
        })
    })
    .await?;
    let Some(file) = file else { return Ok(()) };
    let list = parse_list(&file)?;
    let count = list.pieces.len();
    println!("The source is {} bytes in {} pieces", list.size, count);

    // A disk that won't say is no reason to refuse: writing will fail if it's full.
    if let Some(free) = free_space(path) {
        if list.size > free {
            eprintln!("The film has {} bytes, the disk {} free", list.size, free);
            return Err(JobFailure::no_room());
        }
    }

    // Created here and not on another thread, where it could happen after the job has
    // been cancelled and its files removed. From then on only the open file is used.
    let film = File::create(path).map_err(|e| {
        eprintln!("Failed to create a file for a film in pieces: {}", e);
        JobFailure::server("Source could not be stored")
    })?;
    let size = list.size;
    let film = blocking(move || reserve(&film, size).map(|()| film)).await?;
    let mut writer = FilmWriter::new(film, &list);

    // The node bills by length and progress, and can prove nothing without them. A
    // download that showed neither could outlast the time a session has between proofs.
    crate::set_listed_duration(task_id, list.duration.unwrap_or(0.0));
    shared::update_download_progress(task_id, 0, count);

    let started = std::time::Instant::now();
    let at_once = pieces_at_once(crate::env_u64("PIECES_AT_ONCE", DEFAULT_PIECES_AT_ONCE));
    // `buffered` hands them over in the order of the list, whichever arrives first.
    let mut fetches = futures::stream::iter(list.pieces.into_iter().enumerate())
        .map(|(index, piece)| fetch_piece(portal_url.to_string(), piece, index + 1))
        .buffered(at_once);
    let mut fetched = 0;
    while let Some(bytes) = fetches.next().await {
        let bytes = bytes?;
        writer = blocking(move || writer.add(&bytes).map(|()| writer)).await?;
        fetched += 1;
        if fetched == 1 {
            let measured = duration_from_header(path).await;
            crate::set_source_duration(task_id, measured.unwrap_or(0.0));
        }
        shared::update_download_progress(task_id, fetched, count);
        if fetched % 100 == 0 || fetched == count {
            println!(
                "Fetched {} of {} pieces in {} s, {} at a time",
                fetched,
                count,
                started.elapsed().as_secs(),
                at_once
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::cut_into_pieces;
    use serde_json::{json, Value};

    const CHUNK: usize = 262144;

    /// The list from the S5.js developer's sample, as their code wrote it.
    const SAMPLE: &str = concat!(
        "S5.pro/pieces1\n",
        r#"{"size":5760343,"encryptedSize":5767168,"padding":6473,"#,
        r#""key":"875f7d42adb6f4a9f957e027842b3a2f6dca0e167f669506361dd56dbd4e5fbf","pieces":["#,
        r#"{"hash":"4b7868cf0ec9cb9af8e48205c039d85d76cce4cad2aa922c4123d33f982febec","size":2097280},"#,
        r#"{"hash":"7f2addaf2b9b269ac9c1135fe0ecced69cc97318c1a6ad2ccc42bbdd1f3338f1","size":2097280},"#,
        r#"{"hash":"89aabd6e96664b85d010001e93711d9a910e8af6776e2770053bf739154eafbf","size":1572608}]}"#,
    );

    fn sample_json() -> Value {
        serde_json::from_str(SAMPLE.split_once('\n').unwrap().1).unwrap()
    }

    fn parse_json(json: &Value) -> Result<PieceList, JobFailure> {
        parse_list(format!("S5.pro/pieces1\n{}", json).as_bytes())
    }

    fn accepted(result: Result<PieceList, JobFailure>) -> PieceList {
        match result {
            Ok(list) => list,
            Err(failure) => panic!("refused a valid list: {}", failure.reason),
        }
    }

    fn failure(result: Result<PieceList, JobFailure>, what: &str) -> JobFailure {
        match result {
            Ok(_) => panic!("accepted a list with {}", what),
            Err(failure) => failure,
        }
    }

    fn temp_path() -> String {
        let name = format!("pieces-test-{}", uuid::Uuid::new_v4());
        std::env::temp_dir()
            .join(name)
            .to_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn test_the_number_of_pieces_at_once_stays_in_range() {
        for (setting, expected) in [(0, 1), (1, 1), (3, 3), (16, 16), (5000, 16)] {
            assert_eq!(pieces_at_once(setting), expected);
        }
    }

    #[test]
    fn test_the_sample_list_is_read() {
        let list = accepted(parse_list(SAMPLE.as_bytes()));
        assert_eq!(list.size, 5_760_343);
        assert_eq!(list.key[..4], [0x87, 0x5f, 0x7d, 0x42]);
        let sizes: Vec<u64> = list.pieces.iter().map(|p| p.size).collect();
        assert_eq!(sizes, [2_097_280, 2_097_280, 1_572_608]);
        assert!(list.pieces[2].hash.to_hex().starts_with("89aabd6e"));
    }

    /// An encrypted file is padded with zeros, and they're still there after decryption.
    #[test]
    fn test_padding_after_the_list_is_ignored() {
        let mut padded = SAMPLE.as_bytes().to_vec();
        padded.resize(4080, 0);
        accepted(parse_list(&padded));
    }

    #[test]
    fn test_unknown_fields_are_ignored() {
        let mut json = sample_json();
        json["title"] = json!("later version");
        json["pieces"][0]["note"] = json!([1, 2]);
        accepted(parse_json(&json));
    }

    /// S5.js doesn't send it yet, and a film can do without, so a bad one isn't an error.
    #[test]
    fn test_the_length_of_the_film_is_optional() {
        assert_eq!(accepted(parse_list(SAMPLE.as_bytes())).duration, None);
        for (given, read) in [
            (json!(2), Some(2.0)),
            (json!(7199.96), Some(7199.96)),
            (json!(0), None),
            (json!(-5), None),
            (Value::Null, None),
            (json!("two hours"), None),
        ] {
            let mut json = sample_json();
            json["duration"] = given.clone();
            assert_eq!(accepted(parse_json(&json)).duration, read, "{}", given);
        }
    }

    /// 90 GB is past what 32 bits can count, in the film and in its encrypted size.
    #[test]
    fn test_a_90_gb_film_can_be_listed() {
        let (size, padding) = (90_000_000_000_u64, 123_456_u64);
        let encrypted = size + padding + (size + padding + 262_143) / 262_144 * 16;
        let full = 33_294_320_u64;
        let mut pieces = Vec::new();
        let mut left = encrypted;
        while left > 0 {
            pieces.push(json!({ "hash": "ab".repeat(32), "size": left.min(full) }));
            left -= left.min(full);
        }
        assert_eq!(pieces.len(), 2704);
        let list = accepted(parse_json(&json!({
            "size": size, "encryptedSize": encrypted, "padding": padding,
            "key": "cd".repeat(32), "pieces": pieces,
        })));
        assert_eq!(list.size, size);
        assert_eq!(list.pieces.len(), 2704);
    }

    #[test]
    fn test_other_versions_are_refused_by_name() {
        for first_line in [
            "S5.pro/pieces2\n",
            "S5.pro/pieces10\n",
            "S5.pro/pieces1 \n",
            "S5.pro/pieces\n",
            "S5.pro/pieces",
        ] {
            let list = format!("{}{}", first_line, sample_json());
            assert_eq!(
                failure(parse_list(list.as_bytes()), first_line),
                JobFailure::bad_input("Unsupported version of the list of pieces"),
                "{:?}",
                first_line
            );
        }
    }

    #[test]
    fn test_lists_that_do_not_add_up_are_refused() {
        let change = |edit: &dyn Fn(&mut Value)| {
            let mut json = sample_json();
            edit(&mut json);
            json
        };
        let hash = "ab".repeat(32);
        for (what, json) in [
            ("no size", change(&|j| j["size"] = Value::Null)),
            ("a negative size", change(&|j| j["size"] = json!(-1))),
            ("the wrong size", change(&|j| j["size"] = json!(5_760_342))),
            (
                "an empty film",
                json!({"size": 0, "encryptedSize": 26, "padding": 10, "key": hash,
                       "pieces": [{"hash": hash, "size": 26}]}),
            ),
            ("the wrong padding", change(&|j| j["padding"] = json!(6474))),
            (
                "the wrong total",
                change(&|j| j["encryptedSize"] = json!(5_767_169)),
            ),
            (
                "sizes past 64 bits",
                change(&|j| {
                    j["size"] = json!(u64::MAX);
                    j["padding"] = json!(u64::MAX);
                }),
            ),
            (
                "a total past 64 bits",
                change(&|j| j["encryptedSize"] = json!(u64::MAX)),
            ),
            ("no pieces", change(&|j| j["pieces"] = json!([]))),
            (
                "a missing piece",
                change(&|j| {
                    j["pieces"].as_array_mut().unwrap().pop();
                }),
            ),
            (
                "a piece over the limit",
                json!({"size": 33_552_385, "encryptedSize": 33_554_433, "padding": 0, "key": hash,
                       "pieces": [{"hash": hash, "size": 33_554_433}]}),
            ),
            (
                "an empty piece",
                change(&|j| {
                    let empty = json!({"hash": "ab".repeat(32), "size": 0});
                    j["pieces"].as_array_mut().unwrap().insert(0, empty);
                }),
            ),
            (
                "a piece that ends inside a chunk",
                change(&|j| {
                    j["pieces"][0]["size"] = json!(2_097_279);
                    j["pieces"][1]["size"] = json!(2_097_281);
                }),
            ),
            ("a short key", change(&|j| j["key"] = json!("875f"))),
            (
                "a key that isn't hex",
                change(&|j| j["key"] = json!("x".repeat(64))),
            ),
            ("a key that's a number", change(&|j| j["key"] = json!(875))),
            (
                "a short hash",
                change(&|j| j["pieces"][1]["hash"] = json!("7f2a")),
            ),
        ] {
            assert_eq!(
                failure(parse_json(&json), what),
                JobFailure::bad_input("Invalid list of pieces"),
                "{}",
                what
            );
        }
    }

    #[test]
    fn test_a_list_that_is_cut_short_is_refused() {
        for end in [15, 20, SAMPLE.len() - 1] {
            assert_eq!(
                failure(parse_list(&SAMPLE.as_bytes()[..end]), "its end missing"),
                JobFailure::bad_input("Invalid list of pieces")
            );
        }
    }

    #[test]
    fn test_only_a_file_that_starts_with_the_mark_is_a_list() {
        let path = temp_path();
        for ordinary in [
            &b""[..],
            b"S5.pro/piece",
            b"\0\0\0\x20ftypisom",
            b" S5.pro/pieces1\n{}",
        ] {
            std::fs::write(&path, ordinary).unwrap();
            assert!(read_list(&path).unwrap().is_none(), "{:?}", ordinary);
        }
        std::fs::write(&path, SAMPLE).unwrap();
        assert_eq!(read_list(&path).unwrap().unwrap(), SAMPLE.as_bytes());
        std::fs::remove_file(&path).unwrap();
        assert!(read_list(&path).is_err());
    }

    /// A film of any size gets as far as this, so it can't be read into memory whole.
    #[test]
    fn test_an_endless_list_is_not_read_to_the_end() {
        let path = temp_path();
        std::fs::write(&path, MARK).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(4 * MAX_PIECE_SIZE).unwrap();
        let read = read_list(&path).unwrap().expect("it has the mark");
        std::fs::remove_file(&path).unwrap();
        assert!(read.len() as u64 <= MAX_PIECE_SIZE + MARK.len() as u64);
    }

    fn join(film: &[u8], padding: usize, chunks_per_piece: usize) -> Vec<u8> {
        let cut = cut_into_pieces(film, padding, chunks_per_piece);
        let list = accepted(parse_list(&cut.list));
        let path = temp_path();
        let mut writer = FilmWriter::new(File::create(&path).unwrap(), &list);
        for piece in &cut.pieces {
            writer.add(piece).unwrap();
        }
        let joined = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        joined
    }

    /// The chunk number runs on through the pieces, whatever their size, and the padding
    /// comes off even where it's longer than a chunk, or a piece.
    #[test]
    fn test_pieces_of_any_size_join_into_the_film() {
        let film: Vec<u8> = (0..3 * CHUNK + 1000).map(|i| (i % 251) as u8).collect();
        for chunks_per_piece in [1, 2, 3, 9] {
            for padding in [0, 700, 2 * CHUNK + 5] {
                let joined = join(&film, padding, chunks_per_piece);
                assert!(joined == film, "{} / {}", chunks_per_piece, padding);
            }
        }
        let whole_chunks = &film[..2 * CHUNK];
        assert!(join(whole_chunks, 0, 1) == whole_chunks);
    }

    #[test]
    fn test_pieces_in_the_wrong_order_do_not_decrypt() {
        let cut = cut_into_pieces(&vec![7u8; 3 * CHUNK], 0, 1);
        let list = accepted(parse_list(&cut.list));
        let path = temp_path();
        let mut writer = FilmWriter::new(File::create(&path).unwrap(), &list);
        let result = writer.add(&cut.pieces[1]);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            result.unwrap_err(),
            JobFailure::server("Source decryption failed")
        );
    }

    /// There was room at the start, but another job took it.
    #[test]
    fn test_a_disk_that_fills_up_during_the_download_is_reported_as_no_room() {
        let cut = cut_into_pieces(&vec![7u8; 3 * CHUNK], 0, 1);
        let list = accepted(parse_list(&cut.list));
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let failure = FilmWriter::new(full, &list)
            .add(&cut.pieces[0])
            .unwrap_err();
        assert_eq!(failure.status_code, 507);
    }

    #[test]
    fn test_space_that_cannot_be_reserved_is_no_reason_to_refuse() {
        let device = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        assert!(reserve(&device, 1000).is_ok());
    }

    #[test]
    fn test_free_space_is_that_of_the_disk_the_file_is_on() {
        let dir = std::env::temp_dir();
        assert!(free_space(dir.to_str().unwrap()).unwrap() > 0);
        assert_eq!(free_space("/nonexistent/file"), None);
    }
}
