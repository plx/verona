# Environment

- Working directory: {{ working_directory }}
- Platform: {{ platform }}
- Date: {{ date }}
{% if git %}
- Git branch: {{ git.branch if git.branch else "none (detached HEAD)" }}
{% if git.commit %}
- Git commit: {{ git.commit }}
{% endif %}
- Uncommitted changes: {{ "yes" if git.uncommitted_changes else "no" }}
{% else %}
- Git: the working directory is not in a git repository
{% endif %}
