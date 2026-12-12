use serde::{Deserialize, Serialize};
use sqlx::{FromRow, MySql};
use crate::models::images::ImageModel;

pub const DEFAULT_PAGINATION_LIMIT: u32 = 15;

#[derive(Debug, FromRow, Serialize, Deserialize, Clone)]
pub struct CategoryModel {
    pub id: i32,
    pub name: String,
    pub description: Option<String>,
    pub t: i32,
    pub price: Option<f32>,
    pub father_id: Option<String>,
    #[sqlx(json)]
    pub images: Vec<ImageModel>,
}

/// Builds the category select.
/// Order: SELECT ... JOIN ... [WHERE] GROUP BY ... [ORDER BY / LIMIT]
macro_rules! general_category_select {
    // no WHERE, no tail
    () => {
        general_category_select!("", "")
    };
    // WHERE only
    ($where:expr) => {
        general_category_select!($where, "")
    };
    // WHERE + ORDER BY / LIMIT
    ($where:expr, $tail:expr) => {
        concat!(
            r#"SELECT
    c.id,
    c.name,
    c.description,
    c.t,
    c.price,
    c.father_id,
    CONCAT(
        '[',
        COALESCE(
            GROUP_CONCAT(
                CASE
                    WHEN img.id IS NOT NULL THEN JSON_OBJECT(
                        'id', img.id,
                        'path', img.path,
                        'father_model', img.father_model,
                        'type', img.type
                    )
                END
                SEPARATOR ','
            ),
            ''
        ),
        ']'
    ) AS images
FROM category c
LEFT JOIN image img
    ON img.type = 'category'
   AND img.father_model = CAST(c.id AS CHAR) COLLATE utf8mb4_general_ci "#,
            $where,
            " GROUP BY c.id, c.name, c.description, c.t, c.price, c.father_id ",
            $tail
        )
    };
}

impl CategoryModel {
    pub async fn new_category(
        name: String,
        description: Option<String>,
        t: i32,
        price: Option<f32>,
        father_id: Option<String>,
    ) -> Result<i32, sqlx::Error> {
        let mut pool = crate::get_pool().await.expect("could not get pool connection");
        let r = sqlx::query(
            "INSERT INTO category (name, description, t, price, father_id) VALUES (?, ?, ?, ?, ?)",
        )
            .bind(name)
            .bind(description)
            .bind(t)
            .bind(price)
            .bind(father_id)
            .execute(&mut *pool)
            .await?;
        Ok(r.last_insert_id() as i32)
    }
    pub async fn update_category(
        model_id:String,
        name: String,
        description: Option<String>,
        t: i32,
        price: Option<f32>,
        father_id: Option<String>,
    ) -> Result<i32, sqlx::Error> {
        let mut pool = crate::get_pool().await.expect("could not get pool connection");
        let r = sqlx::query(
            "UPDATE category (name, description, t, price, father_id) VALUES (?, ?, ?, ?, ?) where id = ?",
        )
            .bind(name)
            .bind(description)
            .bind(t)
            .bind(price)
            .bind(father_id)
            .bind(model_id)
            .execute(&mut *pool)
            .await?;
        Ok(r.last_insert_id() as i32)
    }

    /// Permanently deletes a category by `id`. Returns `true` if a row was deleted.
    pub async fn delete_category(id: &i32) -> Result<bool, sqlx::Error> {
        let mut pool = crate::get_pool().await.expect("could not get pool connection");
        let result = sqlx::query("DELETE FROM category WHERE id = ?")
            .bind(id)
            .execute(&mut *pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn get_category(id: &str) -> Result<CategoryModel, sqlx::Error> {
        let mut pool = crate::get_pool().await.expect("could not get pool connection");
        let result = sqlx::query_as::<MySql, CategoryModel>(
            general_category_select!("WHERE c.id = ?"),
        )
            .bind(id)
            .fetch_one(&mut *pool)
            .await?;
        Ok(result)
    }

    pub async fn get_categories_by_page(
        mut page: u32,
    ) -> Result<(i64, Vec<CategoryModel>), sqlx::Error> {
        if page >= 1 {
            page -= 1;
        }
        let offset = page * DEFAULT_PAGINATION_LIMIT;
        let mut pool = crate::get_pool().await.expect("could not get pool connection");

        let categories = sqlx::query_as::<MySql, CategoryModel>(general_category_select!(
            "WHERE c.status = 1",
            "ORDER BY c.created_at DESC LIMIT ? OFFSET ?"
        ))
            .bind(DEFAULT_PAGINATION_LIMIT)
            .bind(offset)
            .fetch_all(&mut *pool)
            .await?;

        let count: i64 = sqlx::query_scalar("SELECT COUNT(id) FROM category WHERE status = 1")
            .fetch_one(&mut *pool)
            .await?;

        Ok((count, categories))
    }
}