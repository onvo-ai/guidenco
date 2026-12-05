//! BlueZ plumbing for the setup service, over D-Bus via `bluer`.

use std::str::FromStr;
use std::sync::Arc;

use bluer::adv::{Advertisement, Type};
use bluer::gatt::local::{
    Application, Characteristic, CharacteristicNotify, CharacteristicNotifyMethod,
    CharacteristicRead, CharacteristicWrite, CharacteristicWriteMethod, Service,
};
use bluer::Uuid;
use futures_util::FutureExt;

use super::*;

fn uuid(s: &str) -> Uuid {
    Uuid::from_str(s).expect("valid UUID")
}

fn read(f: impl Fn() -> Vec<u8> + Send + Sync + 'static) -> Option<CharacteristicRead> {
    let f = Arc::new(f);
    Some(CharacteristicRead {
        read: true,
        fun: Box::new(move |_req| {
            let f = f.clone();
            async move { Ok(f()) }.boxed()
        }),
        ..Default::default()
    })
}

fn write(f: impl Fn(Vec<u8>) + Send + Sync + 'static) -> Option<CharacteristicWrite> {
    let f = Arc::new(f);
    Some(CharacteristicWrite {
        write: true,
        write_without_response: true,
        method: CharacteristicWriteMethod::Fun(Box::new(move |value, _req| {
            let f = f.clone();
            async move {
                f(value);
                Ok(())
            }
            .boxed()
        })),
        ..Default::default()
    })
}

pub async fn run(setup: Arc<SetupService>) -> bluer::Result<()> {
    let session = bluer::Session::new().await?;
    let adapter = session.default_adapter().await?;
    if let Err(e) = adapter.set_powered(true).await {
        tracing::error!(
            "[ble] could not power on the Bluetooth adapter ({e}); is the radio rfkill-blocked?"
        );
        return Err(e);
    }
    adapter.set_alias(setup.name.clone()).await?;

    let s = setup.clone();
    let status = Characteristic {
        uuid: uuid(STATUS_UUID),
        read: read(move || s.status_payload()),
        notify: Some(CharacteristicNotify {
            notify: true,
            method: CharacteristicNotifyMethod::Fun(Box::new({
                let setup = setup.clone();
                move |mut notifier| {
                    let setup = setup.clone();
                    async move {
                        let mut rx = setup.changed.subscribe();
                        while rx.changed().await.is_ok() {
                            if notifier.is_stopped()
                                || notifier.notify(setup.status_payload()).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    .boxed()
                }
            })),
            ..Default::default()
        }),
        ..Default::default()
    };
    let s = setup.clone();
    let networks = Characteristic {
        uuid: uuid(NETWORKS_UUID),
        read: read(move || s.networks_payload()),
        ..Default::default()
    };
    let s = setup.clone();
    let scan = Characteristic {
        uuid: uuid(SCAN_UUID),
        write: write(move |_| s.handle_scan()),
        ..Default::default()
    };
    let s = setup.clone();
    let wifi = Characteristic {
        uuid: uuid(WIFI_UUID),
        // Write-only on purpose: the password must not be readable afterwards.
        write: write(move |v| s.handle_wifi(&v)),
        ..Default::default()
    };
    let (s1, s2) = (setup.clone(), setup.clone());
    let claim = Characteristic {
        uuid: uuid(CLAIM_UUID),
        read: read(move || s1.claim_payload()),
        write: write(move |_| s2.handle_claim()),
        ..Default::default()
    };

    let app = Application {
        services: vec![Service {
            uuid: uuid(SERVICE_UUID),
            primary: true,
            characteristics: vec![status, networks, scan, wifi, claim],
            ..Default::default()
        }],
        ..Default::default()
    };
    let _app = adapter.serve_gatt_application(app).await?;

    // An advertisement is 31 bytes: flags 3, a 128-bit UUID 18, leaving 10 for
    // the name, which an 8-character LocalName fills exactly.
    let short: String = setup.name.chars().take(8).collect();
    let adv = Advertisement {
        advertisement_type: Type::Peripheral,
        service_uuids: [uuid(SERVICE_UUID)].into_iter().collect(),
        local_name: Some(short),
        discoverable: Some(true),
        ..Default::default()
    };
    let _adv = adapter.advertise(adv).await?;
    tracing::info!(
        "[ble] advertising as {:?}; open the setup page to set Wi-Fi or read the token",
        setup.name
    );
    std::future::pending::<()>().await;
    Ok(())
}
