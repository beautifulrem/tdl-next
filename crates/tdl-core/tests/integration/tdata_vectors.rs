use std::fs;
use std::path::Path;

use tdl_core::CoreError;
use tdl_core::tdata::*;
use tdl_protocol::encode_hex_lower as hex_encode;
use tempfile::tempdir;

fn hex_decode(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2));
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn write_array_be(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

fn wrap_inner_le_padded(payload: &[u8]) -> Vec<u8> {
    let raw_len = 4 + payload.len();
    let padded_len = raw_len.div_ceil(16) * 16;
    let mut out = vec![0u8; padded_len];
    let inner_len = padded_len as u32;
    out[0..4].copy_from_slice(&inner_len.to_le_bytes());
    out[4..4 + payload.len()].copy_from_slice(payload);
    out
}

struct SyntheticAccountSpec {
    idx: u32,
    user_id: u64,
    main_dc: i32,
    keys: Vec<(i32, [u8; 256])>,
}

fn write_synthetic_tdata(dir: &Path, passcode: &[u8], accounts: &[SyntheticAccountSpec]) {
    let salt = [0x42u8; LOCAL_ENCRYPT_SALT_SIZE];
    let passcode_key = create_local_key(passcode, &salt);
    let local_key = create_local_key(b"synthetic_local_master", &salt);

    let key_inner = wrap_inner_le_padded(local_key.as_slice());
    let key_encrypted = encrypt_local(&key_inner, &passcode_key).expect("encrypt key");

    let mut info_payload = Vec::new();
    info_payload.extend_from_slice(&(accounts.len() as u32).to_be_bytes());
    for acc in accounts {
        info_payload.extend_from_slice(&acc.idx.to_be_bytes());
    }
    let info_inner = wrap_inner_le_padded(&info_payload);
    let info_encrypted = encrypt_local(&info_inner, &local_key).expect("encrypt info");

    let mut key_data_buf = Vec::new();
    write_array_be(&mut key_data_buf, &salt);
    write_array_be(&mut key_data_buf, &key_encrypted);
    write_array_be(&mut key_data_buf, &info_encrypted);
    fs::write(
        dir.join("key_datas"),
        encode_tdf_file(&key_data_buf, [1, 0, 0, 0]),
    )
    .expect("write key_datas");

    for acc in accounts {
        let mut auth_body = Vec::new();
        auth_body.extend_from_slice(&DBI_MTP_AUTHORIZATION.to_be_bytes());
        auth_body.extend_from_slice(&0u32.to_be_bytes());
        auth_body.extend_from_slice(&u32::MAX.to_be_bytes());
        auth_body.extend_from_slice(&u32::MAX.to_be_bytes());
        auth_body.extend_from_slice(&acc.user_id.to_be_bytes());
        auth_body.extend_from_slice(&(acc.main_dc as u32).to_be_bytes());
        auth_body.extend_from_slice(&(acc.keys.len() as u32).to_be_bytes());
        for (dc_id, key) in &acc.keys {
            auth_body.extend_from_slice(&(*dc_id as u32).to_be_bytes());
            auth_body.extend_from_slice(key);
        }
        let auth_inner = wrap_inner_le_padded(&auth_body);
        let auth_encrypted = encrypt_local(&auth_inner, &local_key).expect("encrypt auth");

        let mut auth_file_payload = Vec::new();
        write_array_be(&mut auth_file_payload, &auth_encrypted);

        let file_key = tdesktop_file_key(&account_data_prefix(acc.idx));
        fs::write(
            dir.join(format!("{file_key}s")),
            encode_tdf_file(&auth_file_payload, [1, 0, 0, 0]),
        )
        .expect("write auth");

        if acc.idx == 0 {
            let cfg_dir = dir.join(&file_key);
            fs::create_dir_all(&cfg_dir).expect("mkdir cfg");

            let mut dc_opts_buf = Vec::new();
            dc_opts_buf.extend_from_slice(&(-1i32).to_be_bytes());
            dc_opts_buf.extend_from_slice(&1i32.to_be_bytes());
            dc_opts_buf.extend_from_slice(&2i32.to_be_bytes());
            dc_opts_buf.extend_from_slice(&((1u32 << 1) | (1u32 << 4)).to_be_bytes());
            dc_opts_buf.extend_from_slice(&443i32.to_be_bytes());
            write_array_be(&mut dc_opts_buf, b"149.154.167.50");
            write_array_be(&mut dc_opts_buf, b"secret");

            let mut cfg_sub = Vec::new();
            cfg_sub.extend_from_slice(&1i32.to_be_bytes());
            cfg_sub.extend_from_slice(&0i32.to_be_bytes());
            write_array_be(&mut cfg_sub, &dc_opts_buf);
            for _ in 0..14 {
                cfg_sub.extend_from_slice(&100i32.to_be_bytes());
            }
            cfg_sub.extend_from_slice(&0u32.to_be_bytes());
            for _ in 0..4 {
                cfg_sub.extend_from_slice(&50i32.to_be_bytes());
            }
            write_array_be(&mut cfg_sub, b"https://t.me/");
            for _ in 0..5 {
                cfg_sub.extend_from_slice(&1000i32.to_be_bytes());
            }
            cfg_sub.extend_from_slice(&4i32.to_be_bytes());
            write_array_be(&mut cfg_sub, b"ap.example.org");
            cfg_sub.extend_from_slice(&1u32.to_be_bytes());
            cfg_sub.extend_from_slice(&0u32.to_be_bytes());
            cfg_sub.extend_from_slice(&1024i32.to_be_bytes());

            let mut cfg_outer = Vec::new();
            write_array_be(&mut cfg_outer, &cfg_sub);
            let cfg_inner = wrap_inner_le_padded(&cfg_outer);
            let cfg_encrypted = encrypt_local(&cfg_inner, &local_key).expect("encrypt cfg");
            let mut cfg_file_payload = Vec::new();
            write_array_be(&mut cfg_file_payload, &cfg_encrypted);
            fs::write(
                cfg_dir.join("configs"),
                encode_tdf_file(&cfg_file_payload, [1, 0, 0, 0]),
            )
            .expect("write configs");
        }
    }
}

#[test]
fn matches_gotd_telegram_file_hash_and_md5_vectors() {
    let data = vec![b'a'; 100];
    let hash = telegram_file_hash(&data, [0, 0, 0, 1]);
    assert_eq!(hex_encode(&hash), "a8a9a138cf3237a94b78d02d03e01681");

    assert_eq!(tdesktop_md5("data"), "D877F783D5D3EF8C18D5027F940662CD");
    assert_eq!(tdesktop_file_key("data"), "D877F783D5D3EF8C");
    assert_eq!(tdesktop_md5("data#1"), "438B3BB129B86F4E9CA19D4CDF58C398");
    assert_eq!(tdesktop_file_key("data#1"), "438B3BB129B86F4E");
    assert_eq!(tdesktop_md5("data#2"), "A7FDF864FBC10B7772ADA161AE3C900E");
    assert_eq!(tdesktop_file_key("data#2"), "A7FDF864FBC10B77");
}

#[test]
fn matches_gotd_local_key_and_legacy_vectors() {
    let legacy_empty = create_legacy_local_key(b"", b"salt");
    assert_eq!(
        hex_encode(legacy_empty.as_slice()),
        "49c9b4503692e6d97dd4dc009d25f0c3ba18f2c24ba2247\
         63e9e9b7a105defea90a7af133c8877199219be40aad81df80\
         3785f07b4ad88cc4a03be6946a3aca1fc74d6bbb74d39d975c\
         59cda120226493b4937ca99c933423ee15352c8e76efc9c3dc\
         b4f5d4ee9f123ee5e339ccfe3c84909290a002bc91d29fa27f\
         66fb736d22bd6d4ab7a5020d31dcd0d491042d78522f2470a4\
         4281cc9315856e1528d5abbe1d78573230d73516eedce9598c\
         dee1052f73e154fce79d9934a66e1b52b1d598861648a4f9d9\
         5a958a5f527c896db63ff7e1dae0db16c66c36ba984faf65f3\
         36fdb4f7efcbaee7f89bf634ef084bbf6e46d91f8ceaf4052e\
         9ea20f49bf243dc"
    );

    let legacy_pass = create_legacy_local_key(b"pass", b"salt");
    assert_eq!(
        hex_encode(legacy_pass.as_slice()),
        "b08653719bf59a6a7c8eb1abae9c267e6e0252a9ea54683\
         806d093c2f1dff9cea4341b3728bca217389026afe6c7b69eb\
         9affc6e3ced50b07e0168fc4ad2cef468f06def70cc932b7e6\
         024f3c92bf3f650ed49df4460b0fbd30358c57c4db14ac7ddb\
         755dff9d1b0b7c664e11bd3460f0f772a9ac1afd880d3be01c\
         8b39ccd44e96248226cbe5623436abb0ef26071eafbc7b8cfb\
         1db72c982dd7a61baa2669ada459e2c6d67ad5e7c1445ed48e\
         0b8e3ec4fbeb5126bec2175508acb9e0e1f9aa2f7ea888e519\
         85b410e41da33fc38d765cb00ace54860069edfc8a35c9650c\
         754989defefc785772fd7eb017b1ef351cf3abcc839ce2c995\
         5981d555bbaefad"
    );

    let modern_empty = create_local_key(b"", b"salt");
    assert_eq!(
        hex_encode(modern_empty.as_slice()),
        "bd73811ec41b37e1bbe6484bbb42cb775d3aa83a453a80\
         380b35f6773319b789a92ca49a8f4607ce412e7955e5916c8\
         8047b237e60e4bcc28d0a21628f07cefad449f996ac42ab30\
         25b80005f9d5d75c12e4927782b12ed77ce15c96e1a44a6bf\
         65dfa67e8228d7351b12336692223cee72d697f226cfee229\
         54196856100d7e1cfc70b0b04deb30190502f3438e06530e1\
         8253d4c3d87daa1d1a0ad27e537f49baf6835cc6b2cf701e7\
         fb8a457d04bd092372c9fc5d9b4cc8be2a62a979333eb736a\
         2e72b6b6e8da385117092e9a4eb0797098e9f2f156f0cdbcd\
         ea5c27d5e2decf1bb383e7b8568ed1f384bf84de414a07595\
         6498c6903d4ac6612c43b7eea"
    );

    let modern_pass = create_local_key(b"pass", b"salt");
    assert_eq!(
        hex_encode(modern_pass.as_slice()),
        "54f00fbe5fbd1ddbc42f290e892032f780dff189d759fc4\
         5f1bb14d03db1a6a37a7ba27402dd53a3429657afc293ff26f\
         15b4df1351502386844e0ab213f4662ffa7dd5e60b0e06abfd\
         5ee0d6b7a266a86cbf3aa5edaa92ab3e992aa20a31becf860f\
         b48689310144c6d1a9d98f90b84675b7fe00c41782e940db04\
         f6bb84babdd350f1d45fc3bb2073d42f36ba47bdfe93d4c969\
         9291b62d0e7bc01765886a9475f412420d9609903f6a654425\
         63de1dbea16f6c8d758ed43a6ccc3cb7fe9c5f9a0df8285deb\
         db25e1d1dd39ecd584a41b161b39ff1becd42735bc44118d39\
         d71aa4ffce8e8559a6b901a17379620e1fadea76cb51a4ff18\
         b7b962ee6076375"
    );
}

#[test]
fn matches_gotd_crypt_local_vector() {
    let key_hex = "e16f98d9f07e5858da7af3f9d0041aa011d233d17e58a905\
        d0821197a56bd0693d8679ffef6320ecbf56a1f61268d1d8\
        b84d161546e71a4bc38d7a25597aeeef55ed016555f166c5\
        e0655f26ee401cee534ed4a267c77aaf2390312bd2ddb5a9\
        40b5d11d5e6cbf6fe4b866f35bac1c7cb00d1627a397a0dc\
        2bc4188cf1e35c6f9fa2b205870370ece6127c3617fcc25c\
        6c2fcc0f4f2ca5cc08a54e8bb0bab9296c0279b22d73bd8b\
        1e9a49119da888e8b91c32674df22ca472a50add60e3b201\
        52388ee97b96a4bb240a138f7923cc8b821afbaa1ef3be51\
        aaa3148325110ecc7e99ba37604b72698efea4ed56bfe554\
        45e72e2b556b13e3cae9e6a9b989b072";
    let key_bytes = hex_decode(key_hex);
    let mut key = [0u8; 256];
    key.copy_from_slice(&key_bytes);

    let expect_encrypted =
        hex_decode("0a9e69c6d8796912aed6a489e6b9f1dd7aea4e5a497e6ee5c2b4050511d9da9d");
    let expect_decrypted = hex_decode("10000000000000010000000000000000");

    let decrypted = decrypt_local(&expect_encrypted, &key).expect("decrypt");
    assert_eq!(decrypted.as_slice(), expect_decrypted.as_slice());

    let encrypted = encrypt_local(&decrypted, &key).expect("encrypt");
    assert_eq!(encrypted, expect_encrypted);
}

#[test]
fn matches_gotd_mtp_authorization_and_dc_option_vectors() {
    let mut test_data = vec![
        0x00, 0x00, 0x00, 0x4b, // dbiMtpAuthorization
        0x00, 0x00, 0x05, 0x30, // mainLength
        0xff, 0xff, 0xff, 0xff, // legacyUserId
        0xff, 0xff, 0xff, 0xff, // legacyMainDcId
        0x00, 0x00, 0x00, 0x00, 0x12, 0x73, 0xab, 0x45, // UserID = 309570373
        0x00, 0x00, 0x00, 0x02, // DC = 2
        0x00, 0x00, 0x00, 0x05, // 5 keys
    ];
    for i in 0..5u8 {
        test_data.extend_from_slice(&[0, 0, 0, i]);
        test_data.extend_from_slice(&vec![i; 256]);
    }
    let auth = parse_mtp_authorization_body(&test_data).expect("parse auth");
    assert_eq!(auth.user_id, 309_570_373);
    assert_eq!(auth.main_dc, 2);
    assert_eq!(auth.keys.len(), 5);
    for i in 0..5i32 {
        assert_eq!(auth.keys[&i].as_bytes()[0], i as u8);
    }
}

fn read_tdata_dir(tdata_dir: &Path, passcode: &[u8]) -> Result<Vec<TdataAccount>, CoreError> {
    let key_tdf = open_tdf_file(tdata_dir, "key_data")?;
    let key_data = parse_key_data(&key_tdf, passcode)?;
    TdataReader::read_dir_with_key_data(tdata_dir, &key_data)
}

#[test]
fn roundtrips_synthetic_tdata_passcode_multi_account_and_rejects_bad_auth() {
    let tmp = tempdir().expect("tempdir");
    let acc0_key = [0x11u8; 256];
    let acc1_key = [0x22u8; 256];
    let specs = vec![
        SyntheticAccountSpec {
            idx: 0,
            user_id: 100_000_001,
            main_dc: 2,
            keys: vec![(2, acc0_key)],
        },
        SyntheticAccountSpec {
            idx: 1,
            user_id: 200_000_002,
            main_dc: 5,
            keys: vec![(5, acc1_key)],
        },
    ];

    let dir_empty = tmp.path().join("empty_pass");
    fs::create_dir_all(&dir_empty).expect("mkdir");
    write_synthetic_tdata(&dir_empty, b"", &specs);
    let loaded = read_tdata_dir(&dir_empty, b"").expect("read empty pass");
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].authorization.user_id, 100_000_001);
    assert_eq!(loaded[0].main_auth_key().expect("k0").as_bytes(), &acc0_key);
    let cfg0 = loaded[0].config.as_ref().expect("mtp config");
    assert_eq!(cfg0.dc_options.len(), 1);
    assert!(cfg0.dc_options[0].media_only());
    assert!(cfg0.dc_options[0].is_static());
    assert_eq!(loaded[1].file_key, tdesktop_file_key("data#2"));
    assert_eq!(loaded[1].authorization.user_id, 200_000_002);
    assert_eq!(loaded[1].main_auth_key().expect("k1").as_bytes(), &acc1_key);

    let dbg = format!("{loaded:?}");
    assert!(dbg.contains("[REDACTED]"));

    let dir_pass = tmp.path().join("with_pass");
    fs::create_dir_all(&dir_pass).expect("mkdir");
    write_synthetic_tdata(&dir_pass, b"secret-pass", &specs);
    let loaded_pass = read_tdata_dir(&dir_pass, b"secret-pass").expect("read pass");
    assert_eq!(loaded_pass.len(), 2);
    assert!(read_tdata_dir(&dir_pass, b"wrong-pass").is_err());

    let mut corrupted = fs::read(dir_empty.join("key_datas")).expect("read");
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0xff;
    fs::write(dir_empty.join("key_datas"), corrupted).expect("corrupt");
    assert!(read_tdata_dir(&dir_empty, b"").is_err());
}

#[test]
fn linux_snap_path_expansion_fixes_tilde_bug() {
    let tmp = tempdir().expect("tempdir");
    let home = tmp.path();
    let legacy = home.join(".TelegramDesktop/tdata");
    fs::create_dir_all(&legacy).expect("mkdir legacy");
    fs::write(legacy.join("settings0"), b"stale").expect("write stale settings0");
    let snap_rev = home.join("snap/telegram-desktop/5913/.local/share/TelegramDesktop");
    fs::create_dir_all(&snap_rev).expect("mkdir snap");
    let xdg = tmp.path().join("xdg-data");

    let paths = discover_tdata_paths_for(TargetOs::Linux, Some(home), None, Some(&xdg));
    assert_eq!(
        paths.first(),
        Some(&legacy),
        "legacy .TelegramDesktop/tdata must keep first priority"
    );
    assert!(
        paths.contains(&home.join(".local/share/TelegramDesktop/tdata")),
        "stale legacy settings0 must not hide modern Linux tdata paths: {paths:?}"
    );
    assert!(
        paths.contains(&snap_rev.join("tdata")),
        "expected expanded snap path in {paths:?}"
    );
    assert!(
        paths.contains(&xdg.join("TelegramDesktop/tdata")),
        "expected XDG_DATA_HOME fallback path in {paths:?}"
    );
    for p in &paths {
        assert!(
            p.starts_with(home),
            "expected expanded path {p:?} to start with {home:?}"
        );
    }
}

#[test]
fn linux_snap_revisions_prefer_current_and_sort_numerically_descending() {
    let tmp = tempdir().expect("tempdir");
    let home = tmp.path();
    let snap_base = home.join("snap/telegram-desktop");
    for dir in ["5913", "6088", "10000", "common"] {
        fs::create_dir_all(
            snap_base
                .join(dir)
                .join(".local/share/TelegramDesktop/tdata"),
        )
        .expect("mkdir snap rev");
    }

    let snap_order = |paths: &[std::path::PathBuf]| -> Vec<String> {
        paths
            .iter()
            .filter_map(|p| p.strip_prefix(&snap_base).ok())
            .filter_map(|rel| rel.components().next())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect()
    };

    // Without `current`, numeric revisions sort descending (10000 > 6088 > 5913) before `common`.
    let paths = discover_tdata_paths_for(TargetOs::Linux, Some(home), None, None);
    assert_eq!(snap_order(&paths), vec!["10000", "6088", "5913", "common"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // Safe single-component `current -> 6088` ranks the real `6088` directory first.
        symlink("6088", snap_base.join("current")).expect("symlink current -> 6088");
        let with_current = discover_tdata_paths_for(TargetOs::Linux, Some(home), None, None);
        assert_eq!(
            snap_order(&with_current),
            vec!["6088", "10000", "5913", "common"]
        );
        assert!(
            !with_current
                .iter()
                .any(|p| p.components().any(|c| c.as_os_str() == "current")),
            "must return real revision dir, never symlink path"
        );

        // Hostile traversal `current -> ../outside` is ignored.
        fs::remove_file(snap_base.join("current")).expect("rm current");
        symlink("../outside", snap_base.join("current")).expect("symlink hostile");
        let with_hostile = discover_tdata_paths_for(TargetOs::Linux, Some(home), None, None);
        assert_eq!(
            snap_order(&with_hostile),
            vec!["10000", "6088", "5913", "common"]
        );
    }
}

#[test]
fn parse_mtp_config_rejects_i32_min_minus_version_without_panicking() {
    let local_key = [0x42u8; 256];

    let mut dc_list_inner = Vec::new();
    dc_list_inner.extend_from_slice(&i32::MIN.to_be_bytes());
    dc_list_inner.extend_from_slice(&0i32.to_be_bytes());

    let mut cfg_inner = Vec::new();
    cfg_inner.extend_from_slice(&1i32.to_be_bytes());
    cfg_inner.extend_from_slice(&0i32.to_be_bytes());
    cfg_inner.extend_from_slice(&(dc_list_inner.len() as u32).to_be_bytes());
    cfg_inner.extend_from_slice(&dc_list_inner);

    let mut root = Vec::new();
    root.extend_from_slice(&(cfg_inner.len() as u32).to_be_bytes());
    root.extend_from_slice(&cfg_inner);

    let payload = wrap_inner_le_padded(&root);

    let encrypted = encrypt_local(&payload, &local_key).expect("encrypt");
    let mut tdf_data = Vec::new();
    tdf_data.extend_from_slice(&(encrypted.len() as u32).to_be_bytes());
    tdf_data.extend_from_slice(&encrypted);

    let tdf = TdfFile {
        version: [0, 0, 0, 1],
        data: tdf_data,
    };
    let err = parse_mtp_config(&tdf, &local_key).expect_err("must reject i32::MIN");
    assert!(matches!(err, CoreError::TdataError(_)));
}

#[test]
fn rejects_oversized_tdf_and_deduplicates_account_indices() {
    let tmp = tempdir().expect("tempdir");
    let oversized_path = tmp.path().join("key_datas");
    let f = fs::File::create(&oversized_path).expect("create oversized");
    f.set_len((MAX_TDF_FILE_BYTES as u64) + 128)
        .expect("set_len");
    let err = open_tdf_file(tmp.path(), "key_data").expect_err("must reject >16 MiB TDF");
    assert!(matches!(err, CoreError::TdataError(_)));

    let dup_dir = tmp.path().join("dup_accounts");
    fs::create_dir_all(&dup_dir).expect("mkdir");
    let k0 = [0x33u8; 256];
    let k1 = [0x44u8; 256];
    let specs = vec![
        SyntheticAccountSpec {
            idx: 0,
            user_id: 101,
            main_dc: 2,
            keys: vec![(2, k0)],
        },
        SyntheticAccountSpec {
            idx: 1,
            user_id: 202,
            main_dc: 4,
            keys: vec![(4, k1)],
        },
        SyntheticAccountSpec {
            idx: 0,
            user_id: 101,
            main_dc: 2,
            keys: vec![(2, k0)],
        },
    ];
    write_synthetic_tdata(&dup_dir, b"", &specs);
    let key_tdf = open_tdf_file(&dup_dir, "key_data").expect("open key_data");
    let key_data = parse_key_data(&key_tdf, b"").expect("parse key_data");
    assert_eq!(key_data.account_indices, vec![0, 1]);
    let loaded = read_tdata_dir(&dup_dir, b"").expect("read deduped");
    assert_eq!(loaded.len(), 2);
}

#[cfg(unix)]
#[test]
fn tdata_reader_rejects_symlinked_config_dir_and_config_file() {
    use std::os::unix::fs::symlink;

    let tmp = tempdir().expect("tempdir");
    let tdata = tmp.path().join("tdata");
    fs::create_dir_all(&tdata).expect("mkdir tdata");
    let specs = vec![SyntheticAccountSpec {
        idx: 0,
        user_id: 777,
        main_dc: 2,
        keys: vec![(2, [0x55u8; 256])],
    }];
    write_synthetic_tdata(&tdata, b"", &specs);

    let file_key = tdesktop_file_key(&account_data_prefix(0));
    let config_dir = tdata.join(&file_key);
    let _ = fs::remove_dir_all(&config_dir);
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).expect("mkdir outside");

    // 1. Symlinked `<tdata>/<file_key>` directory must be rejected.
    symlink(&outside, &config_dir).expect("symlink config_dir");
    let err = read_tdata_dir(&tdata, b"").expect_err("must reject symlinked config_dir");
    assert!(
        matches!(err, CoreError::TdataError(ref m) if m.contains("symlink")),
        "expected symlink TdataError, got {err:?}"
    );
    fs::remove_file(&config_dir).expect("rm symlink config_dir");

    // 2. Symlinked `<tdata>/<file_key>/config0` file must propagate the symlink error.
    fs::create_dir_all(&config_dir).expect("mkdir real config_dir");
    let outside_cfg = outside.join("fake_config");
    fs::write(&outside_cfg, b"TDF$").expect("write outside cfg");
    symlink(&outside_cfg, config_dir.join("config0")).expect("symlink config0");
    let err = read_tdata_dir(&tdata, b"").expect_err("must reject symlinked config0");
    assert!(
        matches!(err, CoreError::TdataError(ref m) if m.contains("symlink")),
        "expected symlink TdataError, got {err:?}"
    );
    fs::remove_file(config_dir.join("config0")).expect("rm symlink config0");

    // 3. Non-regular entry (e.g. directory) at `<tdata>/<file_key>/config0` must fail closed too.
    fs::create_dir(config_dir.join("config0")).expect("mkdir config0");
    let err = read_tdata_dir(&tdata, b"").expect_err("must reject non-regular config0");
    assert!(
        matches!(err, CoreError::TdataError(ref m) if m.contains("not a regular file")),
        "expected non-regular-file TdataError, got {err:?}"
    );
}
