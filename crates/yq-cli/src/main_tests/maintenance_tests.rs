use super::*;

#[tokio::test]
async fn partition_tick_survives_database_failure() {
    // 库连不上时 tick 必须只 warn 返回，不能 panic —— 它是每日维护循环的
    // 内核，panic 等于永久失去 R1 防护。
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
        .expect("惰性池构造不应失败");
    maintenance_partition_tick(&pool).await; // 不 panic 即通过
}
