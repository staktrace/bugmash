extern crate mailparse;
#[macro_use]
extern crate mysql;
extern crate regex;
extern crate victoria_dom;

use std::collections::hash_map::DefaultHasher;
use std::env;
use std::fs;
use std::fs::File;
use std::hash::Hasher;
use std::io::{Read, stdin, Write};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use mailparse::{dateparse, MailHeaderMap, MailParseError, ParsedMail};

use regex::Regex;

use victoria_dom::DOM;

fn save_file(data: &[u8]) -> String {
    let time = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut hasher = DefaultHasher::new();
    hasher.write(data);
    let uniq_name = format!("{}.{:x}", time, hasher.finish());
    {
        let mut file = File::create(&uniq_name).unwrap();
        file.write(data).ok();
    }
    uniq_name
}

fn fail(data_file: &str, msg: &str, err: String) -> ! {
    let err_name = format!("{}.err", data_file);
    {
        let mut file = File::create(err_name).unwrap();
        writeln!(file, "{}", msg).ok();
        writeln!(file, "{:?}", err).ok();
    }
    process::exit(0);
}

fn get_db() -> Result<mysql::Pool, String> {
    let mut mycnf = match env::home_dir() {
        Some(path) => path,
        None => return Err("Home dir not found".to_string()),
    };
    mycnf.push(".bugmash");
    mycnf.push("scraper.mysql.cnf");
    let mut file = File::open(mycnf).map_err(|e| format!("{:?}", e))?;
    let mut connstr = String::new();
    let _ = file.read_to_string(&mut connstr).map_err(|e| format!("{:?}", e))?;
    mysql::Pool::new(db_opts(&connstr)?).map_err(|e| format!("{:?}", e))
}

fn db_opts(connstr: &str) -> Result<mysql::Opts, String> {
    let opts = mysql::Opts::from_url(connstr).map_err(|e| format!("{:?}", e))?;
    let mut builder = mysql::OptsBuilder::from_opts(opts);
    // FROM_UNIXTIME() converts using the session time zone, so pin it to UTC
    // to store timestamps in UTC regardless of the server default.
    builder.init(vec!["SET time_zone = '+00:00'"]);
    Ok(builder.into())
}

fn get_body_with_type(mail: &ParsedMail, body_type: &'static str) -> Result<Option<String>, MailParseError> {
    if mail.ctype.mimetype == body_type {
        return mail.get_body().map(Some);
    }
    for subpart in &mail.subparts {
        if let Some(x) = get_body_with_type(subpart, body_type)? {
            return Ok(Some(x));
        }
    }
    Ok(None)
}

fn get_plain_body(mail: &ParsedMail) -> Result<Option<String>, MailParseError> {
    get_body_with_type(mail, "text/plain")
}

fn get_html_body(mail: &ParsedMail) -> Result<Option<String>, MailParseError> {
    get_body_with_type(mail, "text/html")
}

fn url_parts(footer: String) -> Option<(String, String, Option<String>)> {
    let prefix = "https://github.com/";
    let types = ["/issues/", "/pull/", "/commit/"];
    let hash = "#";
    let slash = "/";

    let repo_ix = footer.find(prefix)? + prefix.len();
    let mut issues_ix = None;
    let mut issues_len = None;
    for t in types.iter() {
        match footer[repo_ix..].find(t) {
            Some(x) => {
                issues_ix = Some(x);
                issues_len = Some(t.len());
                break;
            }
            None => continue,
        }
    }
    let issues_ix = issues_ix? + repo_ix;
    let issues_len = issues_len.unwrap();
    let issuenum_ix = issues_ix + issues_len;
    let end_ix = footer[repo_ix..].find("\n").map(|ix| ix + repo_ix).unwrap_or(footer.len());
    let hash_ix = footer[issuenum_ix..end_ix].find(hash).or_else(|| footer[issuenum_ix..end_ix].find(slash)).map(|ix| ix + issuenum_ix);
    let hash = match hash_ix {
        Some(ix) => Some(String::from(footer[ix..end_ix].trim())),
        None => None,
    };

    return Some((String::from(&footer[repo_ix..issues_ix]),
                 String::from(footer[issuenum_ix..hash_ix.unwrap_or(end_ix)].trim()),
                 hash));
}

fn split_footer(msg: &str) -> (String, Option<String>) {
    // Avoid trying to match newlines directly since they can be either \r\n or \n
    let ix = msg.rfind("You are receiving this because")
                .and_then(|ix| msg[0..ix].rfind("-- "));
    match ix {
        Some(ix) => (String::from(&msg[0..ix]), Some(String::from(&msg[ix..]))),
        None => (String::from(msg), None),
    }
}

fn first_github_url(body: &str) -> Option<(String, String, Option<String>)> {
    let prefix = "https://github.com/";
    let ix = body.find(prefix)? + prefix.len();
    let end_ix = ix + body[ix..].find(char::is_whitespace)?;
    let urlpath = &body[ix..end_ix];
    let slash = "/";
    let org_end_ix = urlpath.find(slash)?;
    let repo_end_ix = org_end_ix + urlpath[org_end_ix..].find(slash)?;
    Some((String::from(&urlpath[0..repo_end_ix]), String::from(&urlpath[repo_end_ix + 1..]), None))
}

fn scrape_github_mail(mail: &ParsedMail) -> Result<(), String> {
    let mut title = mail.headers.get_first_value("Subject").unwrap_or("(no subject)".to_string());
    title = title.trim_start_matches("Re: ").to_string();
    if title.starts_with("[") {
        if let Some(close_bracket) = title.find("]") {
            title = title[close_bracket + 1..].trim().to_string();
        }
    }
    if title.ends_with(")") {
        if let Some(issue_start) = title.rfind("(#") {
            title = title[0..issue_start].trim().to_string();
        }
    }

    let sender = mail.headers.get_first_value("X-GitHub-Sender").unwrap_or("Unknown".to_string());
    let reason = match mail.headers.get_first_value("X-GitHub-Reason") {
        Some(ref s) if s == "review_requested" => "review",
        Some(ref s) if s == "ci_activity" => "review",
        Some(ref s) if s == "author" => "Reporter",
        Some(ref s) if s == "mention" => "CC",
        _ => "Watch",
    };
    let stamp = mail.headers.get_first_value("Date").map(|v| dateparse(&v).unwrap_or(0)).unwrap_or(0);
    let plain_body = match get_plain_body(mail).map_err(|e| format!("{:?}", e))? {
        Some(x) => x,
        None => return Err("No plaintext body found".to_string()),
    };
    let (comment, footer) = split_footer(&plain_body);
    let footer = footer.ok_or("Unable to find footer".to_string())?;
    let (repo, issue, hash) = url_parts(footer)
        .or_else(|| first_github_url(&plain_body))
        .ok_or("Unable to extract URL parts".to_string())?;
    let hash = hash.unwrap_or(String::from(""));

    let id = format!("{}#{}", repo, issue);
    let db = get_db()?;
    db.prep_exec(r#"INSERT INTO metadata (bug, stamp, title, secure, note)
                                 VALUES (:id, FROM_UNIXTIME(:stamp), :title, 0, "")
                                 ON DUPLICATE KEY UPDATE stamp=VALUES(stamp), title=VALUES(title)"#, params! {
        id,
        stamp,
        title,
    }).map_err(|e| format!("{:?}", e))?;

    let result = db.prep_exec(r#"INSERT INTO gh_issues (repo, issue, stamp, reason, hash, author, comment)
                                 VALUES (:repo, :issue, FROM_UNIXTIME(:stamp), :reason, :hash, :sender, :comment)"#, params! {
        repo,
        issue,
        stamp,
        reason,
        hash,
        sender,
        comment,
    }).map_err(|e| format!("{:?}", e))?;
    if result.affected_rows() != 1 {
        return Err(format!("Affected row count for gh_issues was {}, not 1", result.affected_rows()));
    }

    Ok(())
}

fn mail_header(mail: &ParsedMail, header: &str) -> Result<Option<String>, String> {
    Ok(mail.headers.get_first_value(header))
}

fn bugmail_header(mail: &ParsedMail, header: &str) -> Result<Option<String>, String> {
    mail_header(mail, &format!("X-Bugzilla-{}", header))
}

fn bugzilla_normalized_reason(mail: &ParsedMail) -> Result<String, String> {
    let reason = bugmail_header(mail, "Reason")?.ok_or("Unable to find Reason header")?;
    let watch_reason = bugmail_header(mail, "Watch-Reason")?;
    if reason.find("AssignedTo").is_some() {
        Ok("AssignedTo".to_string())
    } else if reason.find("Reporter").is_some() {
        Ok("Reporter".to_string())
    } else if reason.find("CC").is_some() {
        Ok("CC".to_string())
    } else if reason.find("Voter").is_some() {
        Ok("Voter".to_string())
    } else if reason.find("FlagRequest").is_some() {
        // Only involved because of a flag request from/to me; the request
        // itself goes into the requests/reviews tables.
        Ok("CC".to_string())
    } else if reason.find("None").is_some() {
        if watch_reason.is_some() {
            Ok("Watch".to_string())
        } else {
            Err(format!("Empty watch reason with reason {}", reason))
        }
    } else {
        Err(format!("Unrecognized reason {}", reason))
    }
}

fn insert_changes(db: &mysql::Pool, id: &str, stamp: i64, reason: &str, changes: &[(String, String, String)]) -> Result<(), String> {
    let mut stmt = db.prepare(r#"INSERT INTO changes (bug, stamp, reason, field, oldval, newval)
            VALUES (:id, FROM_UNIXTIME(:stamp), :reason, :field, :oldval, :newval)"#).map_err(|e| format!("{:?}", e))?;
    for (field, oldval, newval) in changes {
        stmt.execute(params!{
            id,
            stamp,
            reason,
            field,
            oldval,
            newval
        }).map_err(|e| format!("{:?}", e))?;
    }
    Ok(())
}

fn insert_comments(db: &mysql::Pool, id: &str, stamp: i64, reason: &str, comments: &[(i32, String, String)]) -> Result<(), String> {
    let mut stmt = db.prepare(r#"INSERT INTO comments (bug, stamp, reason, commentnum, author, comment)
            VALUES (:id, FROM_UNIXTIME(:stamp), :reason, :commentnum, :author, :comment)"#).map_err(|e| format!("{:?}", e))?;
    for (commentnum, author, comment) in comments {
        stmt.execute(params!{
            id,
            stamp,
            reason,
            commentnum,
            author,
            comment
        }).map_err(|e| format!("{:?}", e))?;
    }
    Ok(())
}

fn bugmail_body(mail: &ParsedMail) -> Result<DOM, String> {
    let body = match get_html_body(mail).map_err(|e| format!("{:?}", e))? {
        Some(x) => x,
        None => return Err("No html body found".to_string()),
    };
    Ok(DOM::new(&body))
}

fn bugmail_body_text(mail: &ParsedMail) -> Result<String, String> {
    get_plain_body(mail)
        .map_err(|e| format!("{:?}", e))?
        .map(|t| t.replace("\r", ""))
        .ok_or("No plaintext body found".to_string())
}

fn scrape_bugmail_request(mail: &ParsedMail, db: &mysql::Pool, id: &str, stamp: i64) -> Result<(), String> {
    let requestee = bugmail_header(mail, "Flag-Requestee")?;
    let flag = mail_header(mail, "Subject")?
        .and_then(|s| s.split_ascii_whitespace().next().map(str::to_string))
        .ok_or("Got a request type bugmail with no subject, not implemented yet".to_string())?;
    if requestee.is_none() {
        let action = mail_header(mail, "Subject")?
            .and_then(|s| s.split_ascii_whitespace().nth(1).map(str::to_string))
            .ok_or("Got a request type bugmail with no requestee and unexpected subject".to_string())?;
        if action.starts_with("canceled") {
            db.prep_exec(r#"UPDATE requests SET cancelled=1 WHERE bug=:id and attachment=:attachment AND flag=:flag"#, params! {
                id,
                "attachment" => 0,
                flag
            }).map_err(|e| format!("{:?}", e))?;
            return Ok(());
        }
        if action.starts_with("granted:") {
            let author_email = bugmail_header(mail, "Who")?;
            db.prep_exec(r#"INSERT INTO reviews (bug, stamp, attachment, title, flag, author, authoremail, granted, comment)
                            VALUES (:id, FROM_UNIXTIME(:stamp), :attachment, :title, :flag, :author, :author_email, :granted, :comment)"#, params! {
                id,
                stamp,
                "attachment" => 0,
                "title" => "",
                flag,
                "author" => "",
                author_email,
                "granted" => 1,
                "comment" => "",
            }).map_err(|e| format!("{:?}", e))?;
            return Ok(());
        }
        if action == "not" {
            let author_email = bugmail_header(mail, "Who")?;
            db.prep_exec(r#"INSERT INTO reviews (bug, stamp, attachment, title, flag, author, authoremail, granted, comment)
                            VALUES (:id, FROM_UNIXTIME(:stamp), :attachment, :title, :flag, :author, :author_email, :granted, :comment)"#, params! {
                id,
                stamp,
                "attachment" => 0,
                "title" => "",
                flag,
                "author" => "",
                author_email,
                "granted" => 0,
                "comment" => "",
            }).map_err(|e| format!("{:?}", e))?;
            return Ok(());
        }
        return Err("Got a request type bugmail with no requestee, not implemented yet".to_string());
    }
    db.prep_exec(r#"INSERT INTO requests (bug, stamp, attachment, title, flag)
                    VALUES (:id, FROM_UNIXTIME(:stamp), :attachment, :title, :flag)"#, params! {
        id,
        stamp,
        "attachment" => 0,
        "title" => "",
        flag
    }).map_err(|e| format!("{:?}", e))?;
    Ok(())
}

#[derive(Debug, PartialEq)]
struct NewBug {
    title: String,
    author: String,
    description: String,
    changes: Vec<(String, String, String)>,
}

fn parse_bugmail_newbug(mail: &ParsedMail) -> Result<NewBug, String> {
    let dom = bugmail_body(mail)?;
    let mut title = None;
    let author = bugmail_header(mail, "Who")?.ok_or("Couldn't find new bug author".to_string())?;

    let body = bugmail_body_text(mail)?;
    let body_re = Regex::new(r"(?s)Bug ID: .*?\n\n(.*\n\n)?-- \n").unwrap();
    let body_m = body_re.captures(&body).ok_or("Unable to capture new bug description".to_string())?;
    let description = body_m.get(1).map_or("", |m| m.as_str().trim());

    let mut tr_opt = dom.at("div.new table tr");
    while let Some(tr) = tr_opt {
        let field = tr.at("td.c1")
            .map(|d| d.text_all())
            .ok_or("Couldn't find new bug details".to_string())?;
        if field.contains("Summary") {
            title = tr.at("td.c2").map(|d| d.text_all());
            break;
        }
        tr_opt = tr.next();
    }
    let title = title.ok_or("Couldn't find bug summary in new bug details table".to_string())?;

    let changes = scrape_change_table(&dom, "")?;
    Ok(NewBug {
        title,
        author,
        description: description.to_string(),
        changes,
    })
}

#[derive(Debug, PartialEq)]
enum FlagEvent {
    // Someone requested a flag from me.
    Requested { flag: String, attachment: u32 },
    // A flag I requested was granted (Some(true)), denied (Some(false)) or
    // cleared without an answer (None), e.g. a needinfo that was answered.
    Answered { flag: String, attachment: u32, granted: Option<bool>, author: String, author_email: String },
    // Any other flag change (e.g. for flag type cc lists).
    Set,
}

// Since bug 1883428 bugzilla no longer sends separate request bugmails;
// instead "changed request" and "new request" bugmails start with one
// paragraph per flag event relevant to the recipient.
fn parse_flag_events(mail: &ParsedMail) -> Result<Vec<FlagEvent>, String> {
    let body = bugmail_body_text(mail)?;
    let end = ["--- Comment #", "Bug ID: ", "|Removed"].iter()
        .filter_map(|marker| body.find(marker))
        .min()
        .unwrap_or(body.len());
    let requested_re = Regex::new(r"^.* has requested (\S+)(?: for attachment (\d+))? from you on this bug\.$").unwrap();
    let answered_re = Regex::new(r"^Your request for (\S+)(?: on attachment (\d+))? has been (granted|denied|cleared) by (.*)\.$").unwrap();
    let set_re = Regex::new(r"^.* set \S+(?: for attachment \d+)?(?: \(cleared\))?\.$").unwrap();
    let identity_re = Regex::new(r"^(.*) <([^>]*)>$").unwrap();

    let mut events = Vec::new();
    for line in body[0..end].lines() {
        if let Some(m) = requested_re.captures(line) {
            events.push(FlagEvent::Requested {
                flag: m[1].to_string(),
                attachment: m.get(2).map_or(Ok(0), |a| a.as_str().parse()).map_err(|e| format!("{:?}", e))?,
            });
        } else if let Some(m) = answered_re.captures(line) {
            let (author, author_email) = match identity_re.captures(&m[4]) {
                Some(id) => (id[1].to_string(), id[2].to_string()),
                None => (m[4].to_string(), m[4].to_string()),
            };
            events.push(FlagEvent::Answered {
                flag: m[1].to_string(),
                attachment: m.get(2).map_or(Ok(0), |a| a.as_str().parse()).map_err(|e| format!("{:?}", e))?,
                granted: match &m[3] {
                    "granted" => Some(true),
                    "denied" => Some(false),
                    _ => None,
                },
                author,
                author_email,
            });
        } else if set_re.is_match(line) {
            events.push(FlagEvent::Set);
        }
    }
    if events.is_empty() {
        return Err("Unable to find any flag events in request bugmail".to_string());
    }
    Ok(events)
}

fn insert_flag_events(db: &mysql::Pool, id: &str, stamp: i64, events: &[FlagEvent]) -> Result<(), String> {
    for event in events {
        match event {
            FlagEvent::Requested { flag, attachment } => {
                db.prep_exec(r#"INSERT INTO requests (bug, stamp, attachment, title, flag)
                                VALUES (:id, FROM_UNIXTIME(:stamp), :attachment, :title, :flag)"#, params! {
                    id,
                    stamp,
                    attachment,
                    "title" => "",
                    flag
                }).map_err(|e| format!("{:?}", e))?;
            }
            FlagEvent::Answered { flag, attachment, granted: Some(granted), author, author_email } => {
                db.prep_exec(r#"INSERT INTO reviews (bug, stamp, attachment, title, flag, author, authoremail, granted, comment)
                                VALUES (:id, FROM_UNIXTIME(:stamp), :attachment, :title, :flag, :author, :author_email, :granted, :comment)"#, params! {
                    id,
                    stamp,
                    attachment,
                    "title" => "",
                    flag,
                    author,
                    author_email,
                    granted,
                    "comment" => "",
                }).map_err(|e| format!("{:?}", e))?;
            }
            // Cleared requests and other flag changes are already recorded
            // via the change table and comments.
            FlagEvent::Answered { granted: None, .. } | FlagEvent::Set => (),
        }
    }
    Ok(())
}

fn scrape_bugmail_newbug(mail: &ParsedMail, db: &mysql::Pool, id: &str, stamp: i64) -> Result<(), String> {
    let reason = bugzilla_normalized_reason(mail)?;
    let newbug = parse_bugmail_newbug(mail)?;

    db.prep_exec(r#"INSERT INTO newbugs (bug, stamp, reason, title, author, description)
                    VALUES (:id, FROM_UNIXTIME(:stamp), :reason, :title, :author, :description)"#, params! {
        id,
        stamp,
        "reason" => &reason,
        "title" => &newbug.title,
        "author" => &newbug.author,
        "description" => &newbug.description
    }).map_err(|e| format!("{:?}", e))?;

    insert_changes(db, id, stamp, &reason, &newbug.changes)?;

    Ok(())
}

fn scrape_change_table(dom: &DOM, field_prefix: &str) -> Result<Vec<(String, String, String)>, String> {
    // There is one div.diffs table per person who made changes, e.g. when
    // bugzilla batches up changes made by several people into one bugmail.
    let mut changes = Vec::new();
    for diffs in dom.find("div.diffs") {
        changes.append(&mut scrape_diffs_table(&diffs, field_prefix)?);
    }
    Ok(changes)
}

fn scrape_diffs_table(diffs: &DOM, field_prefix: &str) -> Result<Vec<(String, String, String)>, String> {
    let mut changes = Vec::new();
    let mut change_row = diffs.at("tr.head").and_then(|d| d.next());
    while let Some(tr) = change_row {
        let field = tr.at("td.c1")
            .map(|d| d.text_all())
            .ok_or("Couldn't find bug change table field".to_string())?;
        let old = tr.at("td.c2")
            .map(|d| d.text_all())
            .ok_or("Couldn't find bug change table old value".to_string())?;
        let new = tr.at("td.c2")
            .and_then(|d| d.next())
            .map(|d| d.text_all())
            .ok_or("Couldn't find bug change table new value".to_string())?;
        changes.push((format!("{}{}", field_prefix, field), old, new));
        change_row = tr.next();
    }
    Ok(changes)
}

fn parse_bugmail_depchange(mail: &ParsedMail, id: &str) -> Result<Vec<(String, String, String)>, String> {
    let dom = bugmail_body(mail)?;
    // Each dependency that changed state gets its own sentence followed by
    // its own div.diffs table.
    let depbug_re = Regex::new(r"(?i)bug (\d+) depends on bug(?: |&nbsp;)(\d+), which changed state.").unwrap();
    let depbug_texts: Vec<String> = dom.find("body > b").iter().map(|d| d.text_all()).filter(|t| depbug_re.is_match(t)).collect();
    if depbug_texts.is_empty() {
        return Err("Unable to find bug dependency sentence".to_string());
    }
    let tables = dom.find("div.diffs");
    if tables.len() != depbug_texts.len() {
        return Err(format!("Found {} dependency sentences but {} change tables", depbug_texts.len(), tables.len()));
    }

    let mut changes = Vec::new();
    for (depbug_text, table) in depbug_texts.iter().zip(tables.iter()) {
        let depbug_m = depbug_re.captures(depbug_text).unwrap();
        if &depbug_m[1] != id {
            return Err("Dependency sentence referred to wrong bug id".to_string());
        }
        let depbug = &depbug_m[2];
        changes.append(&mut scrape_diffs_table(table, &format!("depbug-{}-", depbug))?);
    }
    Ok(changes)
}

fn scrape_bugmail_depchange(mail: &ParsedMail, db: &mysql::Pool, id: &str, stamp: i64) -> Result<(), String> {
    let reason = bugzilla_normalized_reason(mail)?;
    let changes = parse_bugmail_depchange(mail, id)?;
    insert_changes(db, id, stamp, &reason, &changes)
}

fn scrape_comments(mail: &ParsedMail) -> Result<Vec<(i32, String, String)>, String> {
    let mut comment_tuples = Vec::new();
    let body = bugmail_body_text(mail)?;
    // The trailing "--" of one comment eats the start of the next comment's
    // "--- Comment" header, so only require one leading dash here.
    let body_re = Regex::new(r"(?sU)- Comment #(\d+) from ([^\n]*) ---\n(.*)\n\n--").unwrap();
    for capture in body_re.captures_iter(&body) {
        let comment_num = &capture[1];
        let mut author = String::from(&capture[2]);
        let comment_text = &capture[3];
        let stripped_len = author.len() - " YYYY-mm-dd HH:ii:ss ZZZ".len();
        author.truncate(stripped_len);
        if let Some(idx) = author.find('<') {
            author.truncate(idx);
        }
        comment_tuples.push((comment_num.parse::<i32>().map_err(|e| format!("{:?}", e))?, author, comment_text.to_string()));
    }
    Ok(comment_tuples)
}

fn parse_bugmail_change(mail: &ParsedMail, has_flag_events: bool) -> Result<(Vec<(String, String, String)>, Vec<(i32, String, String)>), String> {
    let dom = bugmail_body(mail)?;
    let changes = scrape_change_table(&dom, "")?;
    let comments = scrape_comments(mail)?;
    // Someone who only gets the bugmail because of a flag event doesn't get
    // the change table, and there might not be a comment either.
    if changes.len() == 0 && comments.len() == 0 && !has_flag_events {
        return Err("Unable to extract meaningful data from changed email".to_string());
    }
    Ok((changes, comments))
}

fn scrape_bugmail_change(mail: &ParsedMail, db: &mysql::Pool, id: &str, stamp: i64, has_flag_events: bool) -> Result<(), String> {
    let reason = bugzilla_normalized_reason(mail)?;
    let (changes, comments) = parse_bugmail_change(mail, has_flag_events)?;
    insert_changes(db, id, stamp, &reason, &changes)?;
    insert_comments(db, id, stamp, &reason, &comments)?;
    Ok(())
}

#[derive(Debug, PartialEq)]
struct BugmailMetadata {
    id: String,
    stamp: i64,
    title: String,
    secure: bool,
}

fn parse_bugmail_metadata(mail: &ParsedMail) -> Result<BugmailMetadata, String> {
    let secure = bugmail_header(mail, "Secure-Email")?.is_some();
    let id = bugmail_header(mail, "ID")?.ok_or("Unable to find bug id".to_string())?;
    let stamp = mail_header(mail, "Date")?.map(|v| dateparse(&v).unwrap_or(0)).unwrap_or(0);

    let subject = mail_header(mail, "Subject")?.ok_or("Unable to find subject header".to_string())?;
    let subject_re = Regex::new(r"(?sU)\[Bug \d+\] (.*)( : \[Attachment.*)?$").unwrap();
    let subject_m = subject_re.captures(&subject).ok_or("Subject header didn't match expected regex".to_string())?;
    let title = subject_m[1].to_string();

    Ok(BugmailMetadata { id, stamp, title, secure })
}

fn scrape_bugzilla_mail(bz_type: &str, mail: &ParsedMail) -> Result<(), String> {
    if bz_type == "nag" {
        return Ok(());
    }

    let BugmailMetadata { id, stamp, title, secure } = parse_bugmail_metadata(mail)?;

    let db = get_db()?;
    db.prep_exec(r#"INSERT INTO metadata (bug, stamp, title, secure, note)
                                 VALUES (:id, FROM_UNIXTIME(:stamp), :title, :secure, "")
                                 ON DUPLICATE KEY UPDATE stamp=VALUES(stamp), title=VALUES(title), secure=VALUES(secure)"#, params! {
        "id" => &id,
        stamp,
        "title" => &title,
        secure,
    }).map_err(|e| format!("{:?}", e))?;

    // "changed request" and "new request" are regular changed/new bugmails
    // that also carry flag events.
    let (bz_type, has_flag_events) = match bz_type.strip_suffix(" request") {
        Some(base_type) => (base_type, true),
        None => (bz_type, false),
    };

    if bz_type == "request" {
        scrape_bugmail_request(mail, &db, &id, stamp)
    } else if secure {
        // you haven't set a PGP/GPG key and this is for a secure bug, so there's no data in it.
        let reason = bugzilla_normalized_reason(mail)?;
        let unknown = "Unknown";
        let changes = vec![ (unknown.to_string(), unknown.to_string(), unknown.to_string()) ];
        insert_changes(&db, &id, stamp, &reason, &changes)?;
        Ok(())
    } else if bz_type == "new" {
        let flag_events = if has_flag_events { parse_flag_events(mail)? } else { Vec::new() };
        scrape_bugmail_newbug(mail, &db, &id, stamp)?;
        insert_flag_events(&db, &id, stamp, &flag_events)
    } else if bz_type == "dep_changed" && !has_flag_events {
        scrape_bugmail_depchange(mail, &db, &id, stamp)
    } else if bz_type == "changed" {
        let flag_events = if has_flag_events { parse_flag_events(mail)? } else { Vec::new() };
        scrape_bugmail_change(mail, &db, &id, stamp, has_flag_events)?;
        insert_flag_events(&db, &id, stamp, &flag_events)
    } else {
        Err(format!("Unknown bugmail type {}", bz_type))
    }
}

fn scrape_phabricator_mail(mail: &ParsedMail) -> Result<(), String> {
    let stamp = mail_header(mail, "Date")?.map(|v| dateparse(&v).unwrap_or(0)).unwrap_or(0);

    let stamps = mail_header(mail, "X-Phabricator-Stamps")?.ok_or("Unable to get stamps header".to_string())?;
    let actor_re = Regex::new(r"actor\((.*?)\)").unwrap();
    let actor_m = actor_re.captures(&stamps).ok_or("Stamps header didn't match actor regex".to_string())?;
    let actor = &actor_m[1];

    let reason = match &stamps {
        s if s.contains("reviewer(@kats)") => "review",
        s if s.contains("author(@kats)") => "Reporter",
        _ => "CC",
    };

    let mut plain_body = match get_plain_body(mail).map_err(|e| format!("{:?}", e))? {
        Some(x) => x,
        None => return Err("No plaintext body found".to_string()),
    };
    if let Some(ix) = plain_body.find("\nREVISION DETAIL") {
        plain_body = plain_body[0..ix].to_string();
    }

    let subject = mail_header(mail, "Subject")?.ok_or("Unable to find subject header".to_string())?;

    let mut bugzilla = false;
    let (phab, title) = if stamps.contains("application(Diffusion)") {
        let subject_re = Regex::new(r"Diffusion[^:]*:(.*)").unwrap();
        let subject_m = subject_re.captures(&subject).ok_or("Subject header didn't match diffusion regex".to_string())?;
        let diff_re = Regex::new(r"Differential Revision: https://phabricator.services.mozilla.com/(D\d+)").unwrap();
        if let Some(diff_m) = diff_re.captures(&plain_body) {
            (diff_m[1].to_string(), subject_m[1].to_string())
        } else {
            let bug_re = Regex::new(r"(?i)bug (\d+)").unwrap();
            let bug_m = bug_re.captures(&subject_m[1]).ok_or("Unrecognized diffusion email type".to_string())?;
            bugzilla = true;
            if let Some(ix) = plain_body.find("\nBRANCHES") {
                plain_body = plain_body[0..ix].to_string();
            }
            (bug_m[1].to_string(), subject_m[1].to_string())
        }
    } else {
        let subject_re = Regex::new(r"Differential.* (D\d+): (.*)").unwrap();
        let subject_m = subject_re.captures(&subject).ok_or("Subject header didn't match differential regex".to_string())?;
        (subject_m[1].to_string(), subject_m[2].to_string())
    };

    let db = get_db()?;
    if bugzilla {
        // Don't update anything on duplicate key, leave bugmail as source of truth
        db.prep_exec(r#"INSERT IGNORE INTO metadata (bug, stamp, title, secure, note)
                                     VALUES (:id, FROM_UNIXTIME(:stamp), :title, :secure, "")"#, params! {
            "id" => &phab,
            stamp,
            "title" => &title,
            "secure" => false,
        }).map_err(|e| format!("{:?}", e))?;
        let result = db.prep_exec(r#"INSERT INTO comments (bug, stamp, reason, commentnum, author, comment)
                        VALUES (:id, FROM_UNIXTIME(:stamp), :reason, 0, :actor, :comment)"#, params! {
            "id" => &phab,
            stamp,
            reason,
            actor,
            "comment" => &plain_body,
        }).map_err(|e| format!("{:?}", e))?;
        if result.affected_rows() != 1 {
            return Err(format!("Affected row count for comments was {}, not 1", result.affected_rows()));
        }
    } else {
        db.prep_exec(r#"INSERT INTO metadata (bug, stamp, title, secure, note)
                                     VALUES (:id, FROM_UNIXTIME(:stamp), :title, :secure, "")
                                     ON DUPLICATE KEY UPDATE stamp=VALUES(stamp), title=VALUES(title), secure=VALUES(secure)"#, params! {
            "id" => &phab,
            stamp,
            "title" => &title,
            "secure" => false,
        }).map_err(|e| format!("{:?}", e))?;
        let result = db.prep_exec(r#"INSERT INTO phab_diffs (revision, stamp, reason, author, comment)
                                     VALUES (:revision, FROM_UNIXTIME(:stamp), :reason, :actor, :comment)"#, params! {
            "revision" => &phab,
            stamp,
            reason,
            actor,
            "comment" => &plain_body,
        }).map_err(|e| format!("{:?}", e))?;
        if result.affected_rows() != 1 {
            return Err(format!("Affected row count for phab_diffs was {}, not 1", result.affected_rows()));
        }
    }

    Ok(())
}

fn main() {
    let mut input = Vec::new();
    {
        let stdin = stdin();
        let mut handle = stdin.lock();
        let len = handle.read_to_end(&mut input);
        len.err().map(|e| fail("stdin-read", "Reading stdin failed", format!("{:?}", e)));
    }

    let saved_file = save_file(&input);
    let mail = mailparse::parse_mail(&input).unwrap_or_else(|e| fail(&saved_file, "Unable to parse mail", format!("{:?}", e)));

    let github_reason = mail.headers.get_first_value("X-GitHub-Reason");
    if github_reason.is_some() {
        scrape_github_mail(&mail).unwrap_or_else(|e| fail(&saved_file, "Error while scraping github mail", e));
        fs::remove_file(&saved_file).unwrap_or_else(|e| fail(&saved_file, "Error removing file after processing", format!("{:?}", e)));
    }

    let bugzilla_type = mail.headers.get_first_value("X-Bugzilla-Type");
    if let Some(bz_type) = bugzilla_type {
        scrape_bugzilla_mail(&bz_type, &mail).unwrap_or_else(|e| fail(&saved_file, "Error while scraping bugzilla mail", e));
        fs::remove_file(&saved_file).unwrap_or_else(|e| fail(&saved_file, "Error removing file after processing", format!("{:?}", e)));
    }

    let phabricator = mail.headers.get_first_value("X-Phabricator-Sent-This-Message");
    if phabricator.is_some() {
        scrape_phabricator_mail(&mail).unwrap_or_else(|e| fail(&saved_file, "Error while scraping phab mail", e));
        fs::remove_file(&saved_file).unwrap_or_else(|e| fail(&saved_file, "Error removing file after processing", format!("{:?}", e)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(name: &str) -> Vec<u8> {
        let path = format!("{}/testdata/{}", env!("CARGO_MANIFEST_DIR"), name);
        fs::read(&path).unwrap_or_else(|e| panic!("Unable to read {}: {:?}", path, e))
    }

    fn change(field: &str, old: &str, new: &str) -> (String, String, String) {
        (field.to_string(), old.to_string(), new.to_string())
    }

    #[test]
    fn test_db_opts_use_utc() {
        let opts = db_opts("mysql://user:pass@localhost/bugmash").unwrap();
        assert_eq!(opts.get_init(), vec!["SET time_zone = '+00:00'".to_string()]);
        assert_eq!(opts.get_db_name().as_deref(), Some("bugmash"));
    }

    #[test]
    fn test_changed() {
        let raw = load("changed.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        assert_eq!(parse_bugmail_metadata(&mail).unwrap(), BugmailMetadata {
            id: "123456".to_string(),
            stamp: 1796871922,
            title: "Widgets render upside down".to_string(),
            secure: false,
        });
        assert_eq!(bugzilla_normalized_reason(&mail).unwrap(), "CC");
        let (changes, comments) = parse_bugmail_change(&mail, false).unwrap();
        assert_eq!(changes, vec![
            change("Status", "NEW", "RESOLVED"),
            change("Resolution", "", "FIXED"),
        ]);
        assert_eq!(comments, vec![
            (3, "Alice Example [:alice] ".to_string(), "Fixed by flipping the widgets.\nShould be in the next nightly.".to_string()),
        ]);
    }

    #[test]
    fn test_changed_multiple_tables() {
        let raw = load("changed-multi.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        let (changes, comments) = parse_bugmail_change(&mail, false).unwrap();
        assert_eq!(changes, vec![
            change("Status", "NEW", "RESOLVED"),
            change("Resolution", "", "FIXED"),
            change("Priority", "--", "P2"),
            change("CC", "", "me@example.com"),
        ]);
        assert_eq!(comments, vec![
            (3, "Alice Example [:alice] ".to_string(), "Fixed by flipping the widgets.\nShould be in the next nightly.".to_string()),
            (4, "Bob Example ".to_string(), "Reopening, still broken on Linux.".to_string()),
        ]);
    }

    #[test]
    fn test_changed_crlf() {
        // Real bugmail arrives with CRLF line endings; header values must not
        // keep a trailing \r and the body must parse the same as with LF.
        let lf = load("changed.eml");
        let crlf = String::from_utf8(lf.clone()).unwrap().replace("\n", "\r\n").into_bytes();
        let lf_mail = mailparse::parse_mail(&lf).unwrap();
        let mail = mailparse::parse_mail(&crlf).unwrap();
        assert_eq!(mail.headers.get_first_value("X-Bugzilla-Type").as_deref(), Some("changed"));
        assert_eq!(parse_bugmail_metadata(&mail).unwrap(), parse_bugmail_metadata(&lf_mail).unwrap());
        assert_eq!(parse_bugmail_metadata(&mail).unwrap().stamp, 1796871922);
        assert_eq!(bugzilla_normalized_reason(&mail).unwrap(), "CC");
        assert_eq!(parse_bugmail_change(&mail, false).unwrap(), parse_bugmail_change(&lf_mail, false).unwrap());
    }

    #[test]
    fn test_changed_request() {
        let raw = load("changed-request.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        assert_eq!(mail.headers.get_first_value("X-Bugzilla-Type").as_deref(), Some("changed request"));
        assert_eq!(bugzilla_normalized_reason(&mail).unwrap(), "CC");
        assert_eq!(parse_flag_events(&mail).unwrap(), vec![
            FlagEvent::Requested { flag: "needinfo".to_string(), attachment: 0 },
        ]);
        let (changes, comments) = parse_bugmail_change(&mail, true).unwrap();
        assert_eq!(changes, vec![change("Flags", "", "needinfo?(me@example.com)")]);
        assert_eq!(comments, vec![
            (5, "Alice Example [:alice] ".to_string(), "Can you take a look at this?".to_string()),
        ]);

        // Flag-only recipients get the flag events and comments but no change table
        let raw = load("changed-request-answered.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        assert_eq!(bugzilla_normalized_reason(&mail).unwrap(), "CC");
        assert_eq!(parse_flag_events(&mail).unwrap(), vec![
            FlagEvent::Answered {
                flag: "review".to_string(),
                attachment: 9000001,
                granted: Some(true),
                author: "Carol Example [:carol]".to_string(),
                author_email: "carol@example.com".to_string(),
            },
            FlagEvent::Answered {
                flag: "feedback".to_string(),
                attachment: 0,
                granted: Some(false),
                author: "Bob Example".to_string(),
                author_email: "bob@example.com".to_string(),
            },
            FlagEvent::Answered {
                flag: "needinfo".to_string(),
                attachment: 0,
                granted: None,
                author: "Bob Example".to_string(),
                author_email: "bob@example.com".to_string(),
            },
        ]);
        let (changes, comments) = parse_bugmail_change(&mail, true).unwrap();
        assert_eq!(changes, vec![]);
        assert_eq!(comments.len(), 1);

        // Plain changed bugmails have no flag events
        let raw = load("changed.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        assert!(parse_flag_events(&mail).is_err());
    }

    #[test]
    fn test_dep_changed() {
        let raw = load("dep_changed.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        assert_eq!(bugzilla_normalized_reason(&mail).unwrap(), "Watch");
        assert_eq!(parse_bugmail_depchange(&mail, "123456").unwrap(), vec![
            change("depbug-345678-Status", "NEW", "RESOLVED"),
            change("depbug-345678-Resolution", "---", "FIXED"),
        ]);
        assert!(parse_bugmail_depchange(&mail, "999999").is_err());

        let raw = load("dep_changed-multi.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        assert_eq!(parse_bugmail_depchange(&mail, "123456").unwrap(), vec![
            change("depbug-345678-Status", "NEW", "RESOLVED"),
            change("depbug-345678-Resolution", "---", "FIXED"),
            change("depbug-456789-Status", "RESOLVED", "REOPENED"),
            change("depbug-456789-Resolution", "FIXED", "---"),
        ]);
    }

    #[test]
    fn test_new() {
        let raw = load("new.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        assert_eq!(parse_bugmail_metadata(&mail).unwrap().title, "New: Gadgets are too shiny");
        assert_eq!(parse_bugmail_newbug(&mail).unwrap(), NewBug {
            title: "Gadgets are too shiny".to_string(),
            author: "bob@example.com".to_string(),
            description: "Steps to reproduce:\n1. Look at a gadget.\n\nIt is too shiny.".to_string(),
            changes: vec![],
        });

        let raw = load("new-request.eml");
        let mail = mailparse::parse_mail(&raw).unwrap();
        assert_eq!(parse_flag_events(&mail).unwrap(), vec![
            FlagEvent::Requested { flag: "review".to_string(), attachment: 9000002 },
        ]);
        assert_eq!(parse_bugmail_newbug(&mail).unwrap().title, "Gadgets are too shiny");
    }
}
