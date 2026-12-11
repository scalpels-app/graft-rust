use laravel::model::model;
use laravel::time::Timestamp;

/// A guestbook entry, in the PHP app's `entries` table.
#[model]
pub struct Entry {
    pub id: i64,
    pub name: String,
    pub message: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub thanked_at: Option<Timestamp>,
    pub thanked_by: Option<String>,
}
