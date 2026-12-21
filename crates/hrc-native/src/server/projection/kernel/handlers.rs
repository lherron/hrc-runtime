//! HRC owns replay; these handlers deliberately declare no cardo idempotency.
use cardo_app::parts::{Failure, Long, Openings, Unfenced};
use cardo_runtime::service::DispatchFailure;
use hrc_domain::{
    annotation::{self, AnnotationAct, AnnotationDelete, AnnotationGet, AnnotationPut},
    image::{self, SeatImagePut},
    owner::OwnerCall,
    send::{self, SeatSend},
    summon,
};
use serde_json::Value;
use std::sync::Arc;

pub(super) fn openings(owner: Arc<super::LocalOwner>) -> anyhow::Result<Openings> {
    let mut openings = Openings::new();
    openings.stop_unsupported("the kernel stops with HRC; restart HRC with `prae node restart`");
    for declaration in hrc_domain::declarations::declarations()["operations"]
        .as_array()
        .expect("operations")
    {
        let declaration: cardo_core::registry::OperationDeclaration =
            serde_json::from_value(declaration.clone())?;
        let name = declaration.name.clone();
        let owner = owner.clone();
        if name == image::OPERATION {
            openings.handler(
                Long::new(declaration, image::TIMEOUT, move |call| {
                    run(&name, call.args.clone(), owner.as_ref()).map_err(failure)
                })
                .into(),
            );
        } else {
            openings.handler(
                Unfenced::new(declaration, move |call| {
                    run(&name, call.args.clone(), owner.as_ref()).map_err(failure)
                })
                .into(),
            );
        }
    }
    Ok(openings)
}

fn run(name: &str, args: Value, local: &super::LocalOwner) -> Result<Value, DispatchFailure> {
    let owner: &dyn OwnerCall = local;
    match name {
        summon::OPERATION => local.summon(args),
        send::OPERATION => SeatSend::parse(args)?.run(owner),
        image::OPERATION => SeatImagePut::parse(args)?.run(owner),
        annotation::GET => AnnotationGet::run(args, owner),
        annotation::PUT => AnnotationPut::parse(args)?.run(owner),
        annotation::ACT => AnnotationAct::parse(args)?.run(owner),
        annotation::DELETE => AnnotationDelete::parse(args)?.run(owner),
        _ => unreachable!("undeclared HRC handler"),
    }
}

fn failure(error: DispatchFailure) -> Failure {
    Failure::new(
        &error.code,
        error.message,
        "read the HRC refusal and refresh the seat before retrying",
    )
    .with_details(error.details)
}
