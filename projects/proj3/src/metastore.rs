//! Catalog in `metastore.json` (replaced by temp file + fsync + rename), data files in `files/`.
//!
//! Tables are immutable and shared through `Arc`, so a query keeps the snapshot it was planned
//! with. Files of a deleted table are removed when the last snapshot using them is dropped.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use proj2::FileReader;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::ColumnDef;

const CATALOG_FILE: &str = "metastore.json";
const CATALOG_TEMP_FILE: &str = "metastore.json.tmp";
const FILES_DIR: &str = "files";
const DATA_FILE_EXTENSION: &str = "isbd";
const FORMAT_VERSION: u32 = 1;

#[derive(Debug)]
pub struct DataFile {
    path: PathBuf,
    name: String,
    rows: u64,
    obsolete: AtomicBool,
}

impl DataFile {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }
}

impl Drop for DataFile {
    fn drop(&mut self) {
        if self.obsolete.load(Ordering::Acquire) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Removed on drop unless `Metastore::append_files` takes it over.
#[derive(Debug)]
pub struct NewDataFile {
    path: PathBuf,
    name: String,
    committed: bool,
}

impl NewDataFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for NewDataFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug)]
pub struct Table {
    pub id: String,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    files: Vec<Arc<DataFile>>,
}

impl Table {
    pub fn files(&self) -> &[Arc<DataFile>] {
        &self.files
    }

    pub fn row_count(&self) -> u64 {
        self.files.iter().map(|file| file.rows).sum()
    }
}

#[derive(Debug)]
pub enum MetastoreError {
    TableExists(String),
    TableNotFound,
    Io(io::Error),
}

impl std::fmt::Display for MetastoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TableExists(name) => write!(f, "table '{name}' already exists"),
            Self::TableNotFound => write!(f, "table does not exist"),
            Self::Io(error) => write!(f, "cannot update the metastore: {error}"),
        }
    }
}

impl std::error::Error for MetastoreError {}

impl From<io::Error> for MetastoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogRecord {
    format_version: u32,
    tables: Vec<TableRecord>,
}

#[derive(Serialize, Deserialize)]
struct TableRecord {
    id: String,
    name: String,
    columns: Vec<ColumnDef>,
    files: Vec<FileRecord>,
}

#[derive(Serialize, Deserialize)]
struct FileRecord {
    name: String,
    rows: u64,
}

pub struct Metastore {
    root: PathBuf,
    files_dir: PathBuf,
    published: RwLock<Arc<[Arc<Table>]>>,
    /// Serializes changes. Readers only lock `published`, so they don't wait for fsync.
    change_lock: Mutex<()>,
}

impl Metastore {
    /// Removes data files the catalog doesn't know about (leftovers of an interrupted COPY).
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        let files_dir = root.join(FILES_DIR);
        fs::create_dir_all(&files_dir)?;
        let _ = fs::remove_file(root.join(CATALOG_TEMP_FILE));

        let tables = match fs::read(root.join(CATALOG_FILE)) {
            Ok(bytes) => {
                let record: CatalogRecord = serde_json::from_slice(&bytes)
                    .map_err(|error| invalid_data(format!("corrupted metastore: {error}")))?;
                if record.format_version != FORMAT_VERSION {
                    return Err(invalid_data(format!(
                        "unsupported metastore format version {}",
                        record.format_version
                    )));
                }
                record
                    .tables
                    .into_iter()
                    .map(|table| load_table(table, &files_dir))
                    .collect::<io::Result<Vec<_>>>()?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let problems = check_catalog(&tables);
        if !problems.is_empty() {
            return Err(invalid_data(format!(
                "the metastore in {} does not agree with the data files:\n  - {}",
                root.display(),
                problems.join("\n  - ")
            )));
        }

        let referenced: HashSet<&str> = tables
            .iter()
            .flat_map(|table| table.files.iter().map(|file| file.name.as_str()))
            .collect();
        for entry in fs::read_dir(&files_dir)? {
            let entry = entry?;
            if !referenced.contains(entry.file_name().to_string_lossy().as_ref()) {
                fs::remove_file(entry.path())?;
            }
        }

        Ok(Self {
            root,
            files_dir,
            published: RwLock::new(tables.into()),
            change_lock: Mutex::new(()),
        })
    }

    pub fn tables(&self) -> Arc<[Arc<Table>]> {
        Arc::clone(
            &self
                .published
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    pub fn table(&self, id: &str) -> Option<Arc<Table>> {
        self.tables().iter().find(|table| table.id == id).cloned()
    }

    pub fn table_by_name(&self, name: &str) -> Option<Arc<Table>> {
        self.tables()
            .iter()
            .find(|table| table.name == name)
            .cloned()
    }

    /// Only checks that the name is unique, the schema is validated by the caller.
    pub fn create_table(
        &self,
        name: String,
        columns: Vec<ColumnDef>,
    ) -> Result<String, MetastoreError> {
        self.change(|tables| {
            if tables.iter().any(|table| table.name == name) {
                return Err(MetastoreError::TableExists(name));
            }
            let id = Uuid::new_v4().to_string();
            let mut changed = tables.to_vec();
            changed.push(Arc::new(Table {
                id: id.clone(),
                name,
                columns,
                files: Vec::new(),
            }));
            Ok((changed, id))
        })
    }

    pub fn delete_table(&self, id: &str) -> Result<(), MetastoreError> {
        let removed = self.change(|tables| {
            let index = tables
                .iter()
                .position(|table| table.id == id)
                .ok_or(MetastoreError::TableNotFound)?;
            let mut changed = tables.to_vec();
            let removed = changed.remove(index);
            Ok((changed, removed))
        })?;
        for file in &removed.files {
            file.obsolete.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub fn new_data_file(&self) -> io::Result<(NewDataFile, File)> {
        let name = format!("{}.{DATA_FILE_EXTENSION}", Uuid::new_v4());
        let path = self.files_dir.join(&name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok((
            NewDataFile {
                path,
                name,
                committed: false,
            },
            file,
        ))
    }

    /// The files must be synced already. If the table was deleted meanwhile, they are removed.
    pub fn append_files(
        &self,
        table_id: &str,
        mut files: Vec<(NewDataFile, u64)>,
    ) -> Result<(), MetastoreError> {
        sync_dir(&self.files_dir)?;
        self.change(|tables| {
            let index = tables
                .iter()
                .position(|table| table.id == table_id)
                .ok_or(MetastoreError::TableNotFound)?;
            let old = &tables[index];
            let mut table_files = old.files.clone();
            table_files.extend(files.iter().map(|(file, rows)| {
                Arc::new(DataFile {
                    path: file.path.clone(),
                    name: file.name.clone(),
                    rows: *rows,
                    obsolete: AtomicBool::new(false),
                })
            }));
            let mut changed = tables.to_vec();
            changed[index] = Arc::new(Table {
                id: old.id.clone(),
                name: old.name.clone(),
                columns: old.columns.clone(),
                files: table_files,
            });
            Ok((changed, ()))
        })?;
        for (file, _) in &mut files {
            file.committed = true;
        }
        Ok(())
    }

    /// The new list is published only after it is saved, so nothing changes if saving fails.
    fn change<T>(
        &self,
        build: impl FnOnce(&[Arc<Table>]) -> Result<(Vec<Arc<Table>>, T), MetastoreError>,
    ) -> Result<T, MetastoreError> {
        let _changing = self
            .change_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (tables, value) = build(&self.tables())?;
        self.persist(&tables)?;
        *self
            .published
            .write()
            .unwrap_or_else(PoisonError::into_inner) = tables.into();
        Ok(value)
    }

    fn persist(&self, tables: &[Arc<Table>]) -> io::Result<()> {
        let record = CatalogRecord {
            format_version: FORMAT_VERSION,
            tables: tables
                .iter()
                .map(|table| TableRecord {
                    id: table.id.clone(),
                    name: table.name.clone(),
                    columns: table.columns.clone(),
                    files: table
                        .files
                        .iter()
                        .map(|file| FileRecord {
                            name: file.name.clone(),
                            rows: file.rows,
                        })
                        .collect(),
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&record).map_err(io::Error::other)?;
        let temp_path = self.root.join(CATALOG_TEMP_FILE);
        let mut file = File::create(&temp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, self.root.join(CATALOG_FILE))?;
        sync_dir(&self.root)
    }
}

fn load_table(record: TableRecord, files_dir: &Path) -> io::Result<Arc<Table>> {
    let files = record
        .files
        .into_iter()
        .map(|file| {
            if Path::new(&file.name).file_name() != Some(file.name.as_ref()) {
                return Err(invalid_data(format!(
                    "invalid data file name '{}' in metastore",
                    file.name
                )));
            }
            Ok(Arc::new(DataFile {
                path: files_dir.join(&file.name),
                name: file.name,
                rows: file.rows,
                obsolete: AtomicBool::new(false),
            }))
        })
        .collect::<io::Result<_>>()?;
    Ok(Arc::new(Table {
        id: record.id,
        name: record.name,
        columns: record.columns,
        files,
    }))
}

/// Any problem found here means lost or broken table data, so the server refuses to start.
fn check_catalog(tables: &[Arc<Table>]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut files = HashSet::new();
    for table in tables {
        if !ids.insert(table.id.as_str()) {
            problems.push(format!("table id '{}' is used more than once", table.id));
        }
        if !names.insert(table.name.as_str()) {
            problems.push(format!(
                "table name '{}' is used more than once",
                table.name
            ));
        }
        let mut column_names = HashSet::new();
        if table.columns.is_empty()
            || !table
                .columns
                .iter()
                .all(|column| !column.name.is_empty() && column_names.insert(&column.name))
        {
            problems.push(format!(
                "table '{}' needs at least one column and unique, non-empty column names",
                table.name
            ));
        }
        let fields: Vec<_> = table.columns.iter().map(ColumnDef::field).collect();
        for file in &table.files {
            if !files.insert(file.name.as_str()) {
                problems.push(format!(
                    "data file '{}' is listed more than once",
                    file.name
                ));
                continue;
            }
            let schema = File::open(&file.path)
                .and_then(|handle| FileReader::new(BufReader::new(handle)))
                .map(|reader| reader.schema() == fields);
            match schema {
                Ok(true) => {}
                Ok(false) => problems.push(format!(
                    "data file '{}' of table '{}' has a different schema than the table",
                    file.name, table.name
                )),
                Err(error) if error.kind() == io::ErrorKind::NotFound => problems.push(format!(
                    "data file '{}' of table '{}' is missing",
                    file.name, table.name
                )),
                Err(error) => problems.push(format!(
                    "data file '{}' of table '{}' cannot be read: {error}",
                    file.name, table.name
                )),
            }
        }
    }
    problems
}

fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn invalid_data(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use proj2::FileWriter;

    use super::*;
    use crate::model::ColumnType;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("proj3-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn columns() -> Vec<ColumnDef> {
        vec![
            ColumnDef {
                name: "id".into(),
                column_type: ColumnType::Int64,
            },
            ColumnDef {
                name: "name".into(),
                column_type: ColumnType::Varchar,
            },
        ]
    }

    fn fields(columns: &[ColumnDef]) -> Vec<proj2::Field> {
        columns.iter().map(ColumnDef::field).collect()
    }

    // the file is empty, only the catalog says it has `rows` rows
    fn add_file(metastore: &Metastore, table_id: &str, rows: u64) -> PathBuf {
        let (file, handle) = metastore.new_data_file().unwrap();
        FileWriter::new(handle, &fields(&columns()))
            .unwrap()
            .finish()
            .unwrap();
        let path = file.path().to_owned();
        metastore
            .append_files(table_id, vec![(file, rows)])
            .unwrap();
        path
    }

    #[test]
    fn catalog_survives_restart() {
        let dir = temp_dir("restart");
        let metastore = Metastore::open(&dir).unwrap();
        let id = metastore.create_table("people".into(), columns()).unwrap();
        metastore.create_table("other".into(), columns()).unwrap();
        let path = add_file(&metastore, &id, 7);
        drop(metastore);

        let metastore = Metastore::open(&dir).unwrap();
        let names: Vec<_> = metastore.tables().iter().map(|t| t.name.clone()).collect();
        assert_eq!(names, ["people", "other"]);
        let table = metastore.table(&id).unwrap();
        assert_eq!(table.columns, columns());
        assert_eq!(table.row_count(), 7);
        assert_eq!(table.files()[0].path(), path);
        assert!(path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn table_names_are_unique() {
        let dir = temp_dir("unique");
        let metastore = Metastore::open(&dir).unwrap();
        let id = metastore.create_table("t".into(), columns()).unwrap();
        assert!(matches!(
            metastore.create_table("t".into(), columns()),
            Err(MetastoreError::TableExists(_))
        ));
        metastore.delete_table(&id).unwrap();
        assert!(matches!(
            metastore.delete_table(&id),
            Err(MetastoreError::TableNotFound)
        ));
        let new_id = metastore.create_table("t".into(), columns()).unwrap();
        assert_ne!(id, new_id);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deleted_files_live_until_last_snapshot_is_dropped() {
        let dir = temp_dir("snapshot");
        let metastore = Metastore::open(&dir).unwrap();
        let id = metastore.create_table("t".into(), columns()).unwrap();
        let path = add_file(&metastore, &id, 1);

        let snapshot = metastore.table_by_name("t").unwrap();
        metastore.delete_table(&id).unwrap();
        assert!(metastore.table_by_name("t").is_none());
        assert!(path.exists(), "running query still uses the file");
        drop(snapshot);
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn snapshots_do_not_see_later_copies() {
        let dir = temp_dir("isolation");
        let metastore = Metastore::open(&dir).unwrap();
        let id = metastore.create_table("t".into(), columns()).unwrap();
        let before = metastore.table(&id).unwrap();
        add_file(&metastore, &id, 3);
        assert_eq!(before.row_count(), 0);
        assert_eq!(metastore.table(&id).unwrap().row_count(), 3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn uncommitted_and_orphaned_files_are_removed() {
        let dir = temp_dir("orphans");
        let metastore = Metastore::open(&dir).unwrap();
        let id = metastore.create_table("t".into(), columns()).unwrap();

        let (file, _) = metastore.new_data_file().unwrap();
        let abandoned = file.path().to_owned();
        drop(file);
        assert!(!abandoned.exists());

        let (file, _) = metastore.new_data_file().unwrap();
        let rejected = file.path().to_owned();
        metastore.delete_table(&id).unwrap();
        assert!(matches!(
            metastore.append_files(&id, vec![(file, 1)]),
            Err(MetastoreError::TableNotFound)
        ));
        assert!(!rejected.exists());

        let id = metastore.create_table("t".into(), columns()).unwrap();
        let kept = add_file(&metastore, &id, 1);
        let orphan = dir.join(FILES_DIR).join("orphan.isbd");
        fs::write(&orphan, b"x").unwrap();
        drop(metastore);
        Metastore::open(&dir).unwrap();
        assert!(kept.exists());
        assert!(!orphan.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn readers_do_not_wait_for_changes() {
        let dir = temp_dir("readers");
        let metastore = Metastore::open(&dir).unwrap();
        metastore.create_table("t".into(), columns()).unwrap();
        let changing = metastore.change_lock.lock().unwrap();
        let (sender, receiver) = mpsc::channel();
        let read = thread::scope(|scope| {
            scope.spawn(|| sender.send(metastore.tables().len()).unwrap());
            let read = receiver.recv_timeout(Duration::from_secs(10));
            // unlock before the scope joins the reader, otherwise a failure would hang
            drop(changing);
            read
        });
        assert_eq!(read, Ok(1));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_refuses_a_catalog_that_does_not_match_the_files() {
        let dir = temp_dir("consistency");
        let metastore = Metastore::open(&dir).unwrap();
        let id = metastore.create_table("t".into(), columns()).unwrap();
        let path = add_file(&metastore, &id, 1);
        drop(metastore);
        let orphan = dir.join(FILES_DIR).join("orphan.isbd");
        fs::write(&orphan, b"x").unwrap();
        let open_error = || match Metastore::open(&dir) {
            Ok(_) => panic!("the metastore should not open"),
            Err(error) => {
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                error.to_string()
            }
        };

        let valid = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(open_error().contains("is missing"));
        assert!(orphan.exists(), "a failed start must not remove files");

        fs::write(&path, b"not a data file").unwrap();
        assert!(open_error().contains("cannot be read"));

        let other_schema = File::create(&path).unwrap();
        FileWriter::new(other_schema, &fields(&columns()[..1]))
            .unwrap()
            .finish()
            .unwrap();
        assert!(open_error().contains("different schema"));

        fs::write(&path, &valid).unwrap();
        let catalog_path = dir.join(CATALOG_FILE);
        let catalog = fs::read(&catalog_path).unwrap();
        let mut edited: serde_json::Value = serde_json::from_slice(&catalog).unwrap();
        let table = edited["tables"][0].clone();
        edited["tables"].as_array_mut().unwrap().push(table);
        fs::write(&catalog_path, edited.to_string()).unwrap();
        let error = open_error();
        assert!(error.contains("table id"), "{error}");
        assert!(
            error.contains("table name 't' is used more than once"),
            "{error}"
        );
        assert!(error.contains("listed more than once"), "{error}");

        fs::write(&catalog_path, catalog).unwrap();
        assert_eq!(Metastore::open(&dir).unwrap().tables().len(), 1);
        assert!(!orphan.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
