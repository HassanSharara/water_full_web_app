// use water_http::http::request::DynamicBodyMapTrait;
use water_http::{WaterController};
use data_holder::{MainDataHolder};
use crate::models::categories::*;

WaterController! {
    holder -> super::MainDataHolder,
    name -> CategoriesController,
    functions -> {
        
        
        GET -> / -> index(context)async{
            let mut page = 0;
            crate::get_page(context,&mut page);
            let categories = db::models::categories::CategoryModel::get_categories_by_page(page).await;
            match categories {

            Ok((total,cat)) => {
                    let paginate = crate::models::categories::PaginatedCategories::new(
                        cat,
                        total as u32,
                        page,
                    );
                    use crate::models::helper::*;
                    // use crate::models::helper::html_list_model::SupportPaginateTableModel;
                    let user = crate::get_session(context);
                    let r = paginate.generate_html_string(user).await;
                    _= context.send_html_text(&r).await;
                    return
                }
            Err(_e) => {
                        _=context.send_status_code_as_final_response(
                        http::status_code::HttpStatusCode::INTERNAL_SERVER_ERROR
                    ).await;
                    return
                }
            }

        }

        GET -> create -> create(context) async {
            use crate::models::helper::*;
            let session = &context.holder.as_ref().unwrap().frontend.as_ref().unwrap().session;
            let htm = super::CreateCategoryUi::new(None,session.csrf_token.clone()).generate_html_string(session)
            .await;
            _= context.send_html_text(&htm).await;
        }


        delete/{id} delete(context) async {
            let id = match id.parse::<i32>() {
                Ok(i)=>i,
                Err(_)=>{ _=context.send_status_code_as_final_response(http::status_code::HttpStatusCode::BAD_REQUEST).await; return}
            };

            let d = db::models::categories::CategoryModel::delete_category(&id).await;
            if d.is_err() {
                crate::set_toast(context,crate::MainLayoutToast::default_error()).await;
            } else {
                _= tokio::fs::remove_dir_all(format!("storage/images/categories_images/{}",id)).await;
                crate::set_toast(context,crate::MainLayoutToast::default_success()).await;
            }
            _= context.redirect(crate::models::sidebar::Page::Categories.get_route()).await;
        }

        edit/{id} edit(context) async {
            let cat =
            match db::models::categories::CategoryModel::get_category(id.as_str()).await {
                Err(_)=> {
                    crate::set_toast(context,crate::MainLayoutToast::default_error()).await;
                    _= context.redirect(crate::models::sidebar::Page::Categories.get_route()).await;
                    return
                }
            Ok(cat) => cat
            };

            use crate::models::helper::*;
            let session = &context.holder.as_ref().unwrap().frontend.as_ref().unwrap().session;
            let mut ui = super::CreateCategoryUi::new(None,session.csrf_token.clone());
            ui.category = Some(cat);
            let htm = ui.generate_html_string(session).await;
            _= context.send_html_text(&htm).await;

        }

        POST
        -> createCatPost
        -> create_post(context) async {
            use water_file_saver::saver::*;
            // let mut name = String::new();
            let _roles = FileSavingRoles::new()
                .with(FileSavingRole::builder("image").images()
                .max_mb(1)
                .required())
                .shared();

            let  form = water_file_saver::field::FormValidator::new()
            .file(FileSavingRole::builder("image").images().required().max_mb(2048))
            .field(water_file_saver::field::FormField::builder("name").required())
            .field(water_file_saver::field::FormField::builder("father_id").number())
            .field(water_file_saver::field::FormField::builder("description").required())
            .field(water_file_saver::field::FormField::builder("t").required().number())
            .shared();

            let result = water_file_saver::field::FormValidator
            ::validate_context(&form,context).await;
            if result.is_err() { return context.send_status_code_as_final_response(http::status_code::HttpStatusCode::BAD_REQUEST).await;}

            let r =  form.first_error(water_file_saver::field::Lang::Ar);
            if let Some(m) = r {
                crate::set_toast(context,crate::MainLayoutToast::Error(m)).await;
            } else {

                let name = form.value_of("name").unwrap();
                let description = form.value_of("description");
                let t = form.value_of("t").map(|t| t.parse::<i32>().unwrap()).unwrap();
                let price = None;
                let father_id = None;
                let mut path = form.file_path("image").unwrap();


                let err = ||async{
                      form.rollback().await;
                      crate::set_toast(context,crate::MainLayoutToast::default_sql_error()).await;
                };

                let save = db::models::categories::CategoryModel::new_category(
                    name,
                    description,
                    t,
                    price,
                    father_id
                ).await;

                match save {

                Ok(id) => {
                        let new_path = format!("storage/images/categories_images/{}/{}",
                            id,
                            &path
                        );

                         path = format!("storage/images/{}",&path);
                        let np = std::path::Path::new(&new_path);
                        if  let Some(parent) = np.parent()
                         && tokio::fs::create_dir_all(parent).await.is_ok()
                        && tokio::fs::rename(&path,&new_path).await.is_ok()
                        {
                           _= tokio::fs::remove_file(&path).await;
                           path = new_path
                        }
                        else {
                             form.rollback().await;
                            _=db::models::categories::CategoryModel::delete_category(&id).await;
                             crate::set_toast(context,crate::MainLayoutToast::default_sql_error()).await;
                        }


                        let save_image = db::models::images::ImageModel::save_image(
                            id,
                            &path,
                            "category",
                        ).await;

                        if save_image.is_err() {
                            _= tokio::fs::remove_file(path).await;
                             _=db::models::categories::CategoryModel::delete_category(&id).await;
                             crate::set_toast(context,crate::MainLayoutToast::default_sql_error()).await;
                        } else {
                            crate::set_toast(context,crate::MainLayoutToast::default_success()).await;
                        }
                    }
                Err(_) => {
                      err().await;
                    }
                }
            }
            let p = crate::models::sidebar::Page::Categories.get_route();
            _= context.redirect(p).await;
        }
    }

    prefix -> ("categories")
}

