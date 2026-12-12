#![allow(async_fn_in_trait)]
pub mod create_html_model;
pub mod html_list_model;
use std::collections::HashMap;
use std::ops::DerefMut;
use yarte::Template;
use data_holder::Session;
use db::models::user::UserDbModel;
use crate::models::layout::{MainLayout, MainLayoutToast};
use crate::models::sidebar::Page;

pub trait AssetsHelper {
     fn asset_path(&self,path:&str)->String{
         format!("/public/MainTemplate/{path}")
     }
     fn route(&self,key:&str)->String{
        self.route_with(key,None)
    } 
    fn route_with(&self,key:&str,map:Option<HashMap<&str,&str>>)->String{
        water_http::get_route(key, map).expect(key)
    }

}

pub trait HtmlRenderer {
    
   async fn generate_html_string(&self,u:& Session) -> String;

    fn generate_html_string_with_active(&self,u:&UserDbModel,page:Page) -> String;
}
impl <T:Template> HtmlRenderer for T {

    async fn generate_html_string(&self,s:& Session)->String{
         let u = s.user_model.as_ref().expect("invalid user");
         let x = self.call().unwrap();
         let mut main = MainLayout::new(&x,u);
         let toast =s.toast.read();
         if let Ok(toast) = toast  {
             main.toast = toast.clone();
             drop(toast);
             let w  = s.toast.write();
             if let Ok( mut toast) = w {
                 let t = toast.deref_mut();
                 *t = MainLayoutToast::None;
             }
             s.save().await;

         }
         main.call().unwrap()
    }



    fn generate_html_string_with_active(&self, u: &UserDbModel, page: Page) -> String {
        let x = self.call().unwrap();
        let main = MainLayout::new_with_page(&x,u,page);
        main.call().unwrap()
    }
}


