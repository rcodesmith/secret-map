# Example text template (format = "text"). Placeholders in comments are replaced too.
["example:dev"]
client_id = "example-dev"
client_secret = "{{pass://Example-Dev/oauth/client_secret}}"
password = {{ pass://Example-Dev/database/password | json }}

["example:prod"]
client_id = "example-prod"
client_secret = "{{pass://Example-Prod/oauth/client_secret}}"
password = {{ pass://Example-Prod/database/password | json }}
