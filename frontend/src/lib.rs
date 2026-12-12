use std::borrow::Cow;
use std::ops::DerefMut;
use water_http::server::HttpContext;
use data_holder::{MainLayoutToast, Session};
use db::models::user::UserDbModel;

pub mod models;
pub mod controllers;

pub fn get_user<'a,const H:usize,const Q:usize>(context:&'a HttpContext<'a,data_holder::MainDataHolder,H,Q>)-> &'a UserDbModel{
    // let session =& context.holder.as_ref().unwrap().frontend.as_ref().unwrap().session;
    let session = get_session(context);
    session.user_model.as_ref().unwrap()
}

pub fn get_session<'a,const H:usize,const Q:usize>(context:&'a HttpContext<'a,data_holder::MainDataHolder,H,Q>)-> &'a Session{
    & context.holder.as_ref().unwrap().frontend.as_ref().unwrap().session
}
pub fn get_session_mut<'a,const H:usize,const Q:usize>(context:&'a mut HttpContext<'a,data_holder::MainDataHolder,H,Q>)-> &'a Session{
    &mut context.holder.as_mut().unwrap().frontend.as_mut().unwrap().session
}
pub async fn set_toast<'a,const H:usize,const Q:usize>(context:&'a  HttpContext<'a,data_holder::MainDataHolder,H,Q>,
main_layout_toast: MainLayoutToast
){
    let session = get_session(context);
    let writer = session.toast.write();
    if let Ok(mut writ) = writer {
        *writ.deref_mut() = main_layout_toast;
    }
    session.save().await;
}


fn get_page<'a,const H:usize,const Q:usize>(context:&'a HttpContext<'a,data_holder::MainDataHolder,H,Q>,page:&mut u32){
    let p = context.get_from_path_query("page").unwrap_or(Cow::Borrowed("1"));
    use std::str::FromStr;
    * page = usize::from_str(p.as_ref()).unwrap_or(0) as u32;
}