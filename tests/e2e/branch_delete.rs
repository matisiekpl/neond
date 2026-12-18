use crate::common::{api, exclusive, is_postgres_running};

const ROUNDS: usize = 8;

#[tokio::test]
async fn deleting_running_branch_stops_its_postgres() {
    let _guard = exclusive().await;
    let api = api().await;

    let organization_id = api.create_organization("Delete Org").await;
    let project_id = api
        .create_project_with_version(&organization_id, "Delete Project", "V14")
        .await;
    let parent = api
        .create_branch(&organization_id, &project_id, "production", None)
        .await;
    let parent_id = parent["id"].as_str().unwrap();

    for round in 0..ROUNDS {
        let branch = api
            .create_branch(&organization_id, &project_id, &format!("preview-{round}"), Some(parent_id))
            .await;
        let branch_id = branch["id"].as_str().unwrap();
        let timeline_id = branch["timeline_id"].as_str().unwrap();

        api.start_endpoint(&organization_id, &project_id, branch_id).await;
        assert!(
            is_postgres_running(timeline_id),
            "postgres of timeline {timeline_id} should run after the endpoint starts"
        );

        api.delete_branch(&organization_id, &project_id, branch_id).await;
        assert!(
            !is_postgres_running(timeline_id),
            "postgres of timeline {timeline_id} is still running after its branch was deleted"
        );
    }
}
