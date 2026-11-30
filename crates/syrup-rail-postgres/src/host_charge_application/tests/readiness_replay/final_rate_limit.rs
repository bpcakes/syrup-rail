use super::*;

#[tokio::test]
async fn final_mutation_rate_limit_persists_account_cooldown_and_releases_target()
-> Result<(), Box<dyn Error>> {
    let database = TestDatabase::start("host_final_rate").await?;
    let result = async {
        sqlx::query(
            r#"
            CREATE TABLE host_charge_targets (
                id uuid PRIMARY KEY,
                billing_scope_id uuid NOT NULL,
                subscriber_id uuid NOT NULL,
                status text NOT NULL,
                amount_cents integer NOT NULL,
                currency text NOT NULL,
                paid_at timestamptz
            )
            "#,
        )
        .execute(&database.pool)
        .await?;
        let account = create_gateway_account(&database.pool, "nmi").await?;
        let subscriber_id = Uuid::now_v7();
        let target_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO host_charge_targets VALUES ($1, $2, $3, 'pending', 1250, 'USD', NULL)",
        )
        .bind(target_id)
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .execute(&database.pool)
        .await?;

        let gateway = Arc::new(FinalModeCheckGateway {
            readiness: Mutex::new(VecDeque::from([
                Ok(GatewayAccountMode::Live),
                Ok(GatewayAccountMode::Live),
            ])),
            sale_calls: AtomicUsize::new(0),
            sale_error: Mutex::new(Some(GatewayNotSubmittedError::RateLimited(
                GatewayDiagnostic::new("host mutation throttled"),
            ))),
            sale_outcome: Mutex::new(None),
        });
        let resolver = Arc::new(StaticResolver {
            gateway: resolved_gateway(account, gateway.clone()),
            calls: AtomicUsize::new(0),
        });
        let admission = Arc::new(PermitAdmission {
            calls: AtomicUsize::new(0),
        });
        let targets = Arc::new(RecordingTargets {
            preflight_calls: AtomicUsize::new(0),
            admission_calls: AtomicUsize::new(0),
            release_transitions: AtomicUsize::new(0),
        });
        let service = SubscriptionBillingService::new(
            database.pool.clone(),
            Arc::new(UnusedOffers),
            resolver,
            admission.clone(),
            Arc::new(TestCoordinator {
                pool: database.pool.clone(),
                events: Arc::new(Mutex::new(Vec::new())),
            }),
        )
        .with_host_charge_targets(targets.clone());
        let command = ChargeHostTarget::new(
            syrup_rail::BillingScopeId::new(account.billing_scope_id),
            syrup_rail::SubscriberId::new(subscriber_id),
            HostChargeTargetId::new(target_id),
            GatewayConfigurationId::new(account.gateway_configuration_id),
            PaymentToken::new("tok_host_final_rate")?,
            IdempotencyKey::new("host-final-rate")?,
            None,
        );

        let error = service
            .charge_host_target(command)
            .await
            .expect_err("the provider throttle must remain typed");
        assert!(matches!(
            error,
            SubscriptionBillingServiceError::GatewayNotSubmitted(
                GatewayNotSubmittedError::RateLimited(_)
            )
        ));
        let attempt: (String, Option<String>, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT status, resolution_code, submitted_at FROM billing_payment_attempts \
             WHERE billing_scope_id = $1 AND subscriber_id = $2",
        )
        .bind(account.billing_scope_id)
        .bind(subscriber_id)
        .fetch_one(&database.pool)
        .await?;
        assert_eq!(
            attempt,
            (
                "failed".to_owned(),
                Some("gateway_account_rate_limited_before_submission".to_owned()),
                None,
            )
        );
        let account_cooldown_is_active: bool = sqlx::query_scalar(
            "SELECT mutation_rate_limited_until > clock_timestamp() \
             FROM billing_gateway_accounts WHERE id = $1",
        )
        .bind(account.gateway_account_id)
        .fetch_one(&database.pool)
        .await?;
        assert!(account_cooldown_is_active);
        assert!(gateway.readiness.lock().await.is_empty());
        assert_eq!(gateway.sale_calls.load(Ordering::SeqCst), 1);
        assert_eq!(admission.calls.load(Ordering::SeqCst), 1);
        assert_eq!(targets.release_transitions.load(Ordering::SeqCst), 1);
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = database.cleanup().await;
    result?;
    cleanup?;
    Ok(())
}
