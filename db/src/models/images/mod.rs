use serde::{Deserialize, Serialize};
use sqlx::{FromRow};

#[derive(Debug, FromRow, Serialize, Deserialize, Clone)]
pub struct ImageModel {
    pub id:i32,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub linked_model_type:String,
    pub path:String,
    pub father_model:Option<String>,
}


impl ImageModel {

    pub async fn save_image(father_model:i32,path:&str,father_type:&str)->Result<i32, sqlx::Error> {
        let mut pool = crate::get_pool().await.expect("could not get pool connection");
        let r = sqlx::query("INSERT INTO image (type,father_model,path) VALUES (?,?,?)")
            .bind(father_type)
            .bind(father_model)
            .bind(path)
            .execute(&mut *pool).await?;
        let id = r.last_insert_id() as i32;
        Ok(id)
    }
}