#!/usr/bin/env bash

cat $1 | ./decrypt_mail.awk | ./target/release/scraper
